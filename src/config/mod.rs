pub mod deny;

use std::fs;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

pub use deny::{DenyList, PathMatcher, default_patterns};

use crate::Result;

pub const DEFAULT_RENDER_OUTPUT_DIR: &str = ".memhub/rendered";

pub const DEFAULT_RECALL_MAX_RESULTS: usize = 6;
/// FTS weight in recall's blended fusion score (`[retrieval.scoring]
/// fts_weight`). Recall-only as of the R11 knob split (issue #73) — the
/// code locator's independent knob is `DEFAULT_CODE_INDEX_FTS_WEIGHT`
/// under `[code_index]`. The two structs used to share this single
/// constant, so tuning recall's blend silently retuned locate's too;
/// they are now separate fields with separate (if numerically equal)
/// defaults.
pub const DEFAULT_FTS_WEIGHT: f64 = 0.5;
/// Vector weight in recall's blended fusion score, hybrid mode only.
/// Recall-only as of the R11 split — see `DEFAULT_CODE_INDEX_VECTOR_WEIGHT`.
pub const DEFAULT_VECTOR_WEIGHT: f64 = 0.5;
/// Retired: recall no longer demotes stale facts (decision 236 —
/// staleness is informational: a stale fact ranks like a fresh one and
/// carries `stale: true`). `[retrieval.scoring] stale_penalty` still
/// loads, because `memhub init` pinned it into every existing project
/// config, but it is ignored and never written to new configs;
/// `memhub doctor` reports it as an ignored setting.
pub const DEFAULT_STALE_PENALTY: f64 = 0.3;
/// Blended-score demotion applied to a superseded fact/decision in recall
/// (Wave 3 L3, decision 145's demote-with-link ruling). A superseded row is
/// not excluded for supersession alone — it is tagged `superseded_by: N` and
/// pushed down. Before retirement this also applied to every eligible
/// superseded fact; now retired facts are excluded independently.
/// Supersession is an explicit "this was replaced" signal, stronger than
/// mere age, yet still a demotion rather than a filter.
pub const DEFAULT_SUPERSEDED_PENALTY: f64 = 0.4;
/// Half-life in days for optional continuous age decay in recall scoring
/// (Wave 3 L6). `0` is the default and means **OFF**: `score()` applies a
/// decay multiplier of exactly `1.0`, an IEEE-754 no-op, so an untouched
/// install scores byte-identically to pre-L6 memhub. When set `> 0`, a
/// candidate's blended relevance is multiplied by `2^(-age_days / half_life)`
/// — halving every `age_half_life_days` — keyed on `verified_at` for facts
/// and `updated_at` for *done* tasks. Decisions and doc chunks are excluded
/// entirely (Q2 / decision 145: decisions retire by supersession, not age),
/// as are never-verified facts and all non-done tasks (previously
/// open/blocked, now also dropped). Under the
/// cross-encoder re-ranker the practical effect is limited — decay mostly
/// shifts which candidates enter the rerank pool, not the final reranked
/// order (see `recall::finalize`).
pub const DEFAULT_AGE_HALF_LIFE_DAYS: i64 = 0;
/// Default cross-encoder cutoff (`[retrieval.scoring] rerank_cutoff`,
/// decision 235). Recall returns hits in strict re-ranker score order for
/// the calling agent to judge; this one low cutoff only drops nonsense, for
/// every row type. Re-measured 2026-10-17 on 344 blind questions across six
/// repositories: at -7.0 only 5 questions came back empty and 313 (91%) had
/// an answer in the top 3, against 19 and 297 (86%) at -5.0, while 46 of 54
/// off-topic probes still returned nothing (49 at -5.0). It replaces the
/// retired relevance floors `min_rerank_score` (2.0) and
/// `doc_min_rerank_score` (0.0), which every existing config pins, hence a
/// key of its own.
pub const DEFAULT_RERANK_CUTOFF: f32 = -7.0;
pub const DEFAULT_ACCEPTED_ONLY: bool = false;
/// Retired setting (decision 236): staleness only flags, it never filters.
/// Before fact retirement this applied to every otherwise eligible stale
/// fact; now retired facts are independently excluded. `[retrieval]
/// include_stale_by_default` still loads, because older configs pin it
/// (often as `false`), but it is ignored and never written to new
/// configs; `memhub doctor` reports it as an ignored setting. The
/// staleness horizon itself is `DEFAULT_FACT_STALE_AFTER_DAYS`.
pub const DEFAULT_INCLUDE_STALE: bool = true;
/// Recall's fact-staleness horizon in days. An unverified fact, or one last
/// verified more than this many days ago, is stale. Before retirement,
/// eligible stale facts were flagged `stale: true`, not excluded or demoted
/// for staleness alone. This still holds for non-retired facts.
/// The default still matches the long-standing hardcoded window
/// (`models::FACT_STALE_AFTER_DAYS`, which still drives the non-recall
/// fact-hygiene surfaces — `fact list`, render, stats).
pub const DEFAULT_FACT_STALE_AFTER_DAYS: i64 = crate::models::FACT_STALE_AFTER_DAYS;
pub const DEFAULT_USE_RERANKER: bool = true;
pub const DEFAULT_RERANK_CANDIDATE_POOL: usize = 20;
/// Most default-included doc chunks the re-rank pool may hold.
pub const DEFAULT_RERANK_DOC_CAP: usize = 3;
/// Docs are opt-in to default recall (decision 86). Auto-flipped to
/// true by the first successful `memhub doc add` in a project so the
/// user-pointed write that establishes docs also wires up retrieval.
pub const DEFAULT_INCLUDE_DOCS_IN_DEFAULT: bool = false;

/// Token-accounting subsystem defaults. Master switch ships off so
/// new installs and pre-decision-74 installs stay silent until the
/// user opts in via `memhub metrics enable`. Sub-switches default on
/// so a single `enable` lights up both component A (recall proxy) and
/// component B (transcript scraper); B can be disabled independently
/// if the transcript shape shifts. See decision 74.
pub const DEFAULT_METRICS_ENABLED: bool = false;
pub const DEFAULT_METRICS_RECALL_PROXY: bool = true;
pub const DEFAULT_METRICS_SESSION_ACCOUNTING: bool = true;
pub const DEFAULT_METRICS_TOKENIZER: &str = "tiktoken-cl100k";
pub const DEFAULT_METRICS_RETENTION_DAYS: u32 = 90;
/// Tokenizer calibration multiplier (task 63). `1.0` is an uncalibrated
/// passthrough; `memhub metrics calibrate` measures and writes back the
/// real cl100k→Anthropic ratio. Per-machine, never committed.
pub const DEFAULT_METRICS_CALIBRATION_FACTOR: f64 = 1.0;

/// Machine-global memory (M9). Off by default and per-repo: a repo
/// opts into reading from / writing to the machine-wide
/// `~/.memhub/global.sqlite` store via `memhub global enable`. The
/// global store itself is machine-wide; this flag is the per-repo
/// consumption + write gate.
pub const DEFAULT_GLOBAL_ENABLED: bool = false;

/// Cross-machine Drive sync (M10). Off by default and per-repo: a repo
/// opts in via `memhub sync enable`. memhub itself stays offline — this
/// only governs the local-file `sync snapshot|status|adopt|commit`
/// commands; the agent's Drive access is the transport. `project_id` is
/// normally derived from the git remote URL and left empty here; it is
/// only set when a repo has no git remote and the operator must pin an
/// identity for the Drive folder. See addendum
/// `docs/reference/memhub-prd-addendum-m10-drive-sync.md`.
pub const DEFAULT_SYNC_ENABLED: bool = false;

/// Wave 5 gc hardening (U5/U8, decision Q12/Q16). All off by default —
/// `memhub gc`'s output for these classes is byte-identical to
/// pre-Wave-5 memhub until a repo explicitly opts in here. There is
/// deliberately no CLI flag for any of these: they are persisted,
/// per-repo policy choices, not one-off command-line switches. See
/// `commands::gc` for what each flag does.
pub const DEFAULT_GC_PRUNE_SUPERSEDED_INCREMENTAL: bool = false;
pub const DEFAULT_GC_PRUNE_LARGE_THIRDPARTY: bool = false;
pub const DEFAULT_GC_DELETE_STALE_BACKUPS: bool = false;

/// Retention horizon in days for archived session transcripts (Wave 6 W3,
/// issue #96). Only consulted once a machine opts into `[wrap_up]
/// verbosity = "transcript"`. The archiver prunes archive files and their
/// `session_transcripts` pointer rows older than this many days on each
/// run. `0` disables pruning (keep forever), mirroring the "0 = off"
/// convention of `age_half_life_days`. Kept equal to
/// `DEFAULT_METRICS_RETENTION_DAYS` (90) so the two on-disk-artifact
/// retention knobs share one obvious baseline.
pub const DEFAULT_WRAP_UP_TRANSCRIPT_RETENTION_DAYS: u32 = 90;
/// Fat-finger ceiling for `transcript_retention_days` in `memhub doctor`'s
/// range check (100 years). Any positive value below this is legitimate;
/// the guard only catches an obviously mistaken horizon. `0` (disabled)
/// stays valid. Not a hard limit on the type — a u32 already bounds it —
/// just a sanity band, in the spirit of the `fact_stale_after_days >= 1`
/// and `age_half_life_days >= 0` guards.
pub const MAX_WRAP_UP_TRANSCRIPT_RETENTION_DAYS: u32 = 36_500;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum RetrievalMode {
    /// FTS5-only recall. Embeddings table is not populated on writes.
    /// The opt-out; it was the default before issue #382.
    Fts,
    /// Hybrid SQL+RAG recall. Writes eagerly embed source rows. The
    /// default for a config that omits `mode` (issue #382).
    #[default]
    Hybrid,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RetrievalScoringConfig {
    /// Recall-only; see `[code_index] fts_weight` for the independent
    /// locate knob (R11 split, issue #73).
    #[serde(default = "default_fts_weight")]
    pub fts_weight: f64,
    /// Recall-only; see `[code_index] vector_weight`.
    #[serde(default = "default_vector_weight")]
    pub vector_weight: f64,
    /// Ignored (decision 236); see `DEFAULT_STALE_PENALTY`. Parsed so
    /// configs that pin it keep loading, never written back.
    #[serde(default = "default_stale_penalty", skip_serializing)]
    pub stale_penalty: f64,
    /// Blended-score demotion for a superseded fact/decision (Wave 3 L3).
    /// Before retirement, eligible superseded rows were demoted and tagged
    /// `superseded_by: N`, not excluded for supersession. That still holds
    /// for decisions and non-retired facts; retired facts are excluded
    /// separately. Defaults to `DEFAULT_SUPERSEDED_PENALTY`.
    #[serde(default = "default_superseded_penalty")]
    pub superseded_penalty: f64,
    /// Half-life in days for optional continuous age decay (Wave 3 L6).
    /// `0` (default) = OFF and leaves scoring byte-identical to pre-L6
    /// memhub; `> 0` scales a candidate's blended relevance by
    /// `2^(-age_days / age_half_life_days)`, keyed on `verified_at` (facts)
    /// and `updated_at` (done tasks). Decisions and doc chunks are excluded
    /// (Q2 / decision 145). See `DEFAULT_AGE_HALF_LIFE_DAYS`.
    #[serde(default = "default_age_half_life_days")]
    pub age_half_life_days: i64,
    /// Cross-encoder cutoff: a candidate whose re-ranker score is below it
    /// is not returned, whatever its row type (decision 235). Ignored in fts
    /// mode and when `use_reranker = false`. See `DEFAULT_RERANK_CUTOFF`.
    #[serde(default = "default_rerank_cutoff")]
    pub rerank_cutoff: f32,
    /// Ignored (decision 235); replaced by `rerank_cutoff`. Parsed so
    /// configs that pin it keep loading, never written back.
    #[serde(default, skip_serializing)]
    pub min_rerank_score: f32,
    /// Ignored (decision 235); replaced by `rerank_cutoff`. Parsed so
    /// configs that pin it keep loading, never written back.
    #[serde(default, skip_serializing)]
    pub doc_min_rerank_score: f32,
}

impl Default for RetrievalScoringConfig {
    fn default() -> Self {
        Self {
            fts_weight: DEFAULT_FTS_WEIGHT,
            vector_weight: DEFAULT_VECTOR_WEIGHT,
            stale_penalty: DEFAULT_STALE_PENALTY,
            superseded_penalty: DEFAULT_SUPERSEDED_PENALTY,
            age_half_life_days: DEFAULT_AGE_HALF_LIFE_DAYS,
            rerank_cutoff: DEFAULT_RERANK_CUTOFF,
            min_rerank_score: 0.0,
            doc_min_rerank_score: 0.0,
        }
    }
}

fn default_fts_weight() -> f64 {
    DEFAULT_FTS_WEIGHT
}
fn default_vector_weight() -> f64 {
    DEFAULT_VECTOR_WEIGHT
}
fn default_stale_penalty() -> f64 {
    DEFAULT_STALE_PENALTY
}
fn default_superseded_penalty() -> f64 {
    DEFAULT_SUPERSEDED_PENALTY
}
fn default_age_half_life_days() -> i64 {
    DEFAULT_AGE_HALF_LIFE_DAYS
}
fn default_rerank_cutoff() -> f32 {
    DEFAULT_RERANK_CUTOFF
}
fn default_include_docs_in_default() -> bool {
    DEFAULT_INCLUDE_DOCS_IN_DEFAULT
}
fn default_max_results() -> usize {
    DEFAULT_RECALL_MAX_RESULTS
}
fn default_accepted_only() -> bool {
    DEFAULT_ACCEPTED_ONLY
}
fn default_include_stale() -> bool {
    DEFAULT_INCLUDE_STALE
}
fn default_fact_stale_after_days() -> i64 {
    DEFAULT_FACT_STALE_AFTER_DAYS
}
fn default_use_reranker() -> bool {
    DEFAULT_USE_RERANKER
}
fn default_rerank_candidate_pool() -> usize {
    DEFAULT_RERANK_CANDIDATE_POOL
}
fn default_rerank_doc_cap() -> usize {
    DEFAULT_RERANK_DOC_CAP
}
fn default_metrics_enabled() -> bool {
    DEFAULT_METRICS_ENABLED
}
fn default_metrics_recall_proxy() -> bool {
    DEFAULT_METRICS_RECALL_PROXY
}
fn default_metrics_session_accounting() -> bool {
    DEFAULT_METRICS_SESSION_ACCOUNTING
}
fn default_metrics_transcripts_dir() -> String {
    String::new()
}
fn default_metrics_tokenizer() -> String {
    DEFAULT_METRICS_TOKENIZER.to_string()
}
fn default_metrics_retention_days() -> u32 {
    DEFAULT_METRICS_RETENTION_DAYS
}
fn default_metrics_calibration_factor() -> f64 {
    DEFAULT_METRICS_CALIBRATION_FACTOR
}
fn default_global_enabled() -> bool {
    DEFAULT_GLOBAL_ENABLED
}
fn default_sync_enabled() -> bool {
    DEFAULT_SYNC_ENABLED
}
fn default_gc_prune_superseded_incremental() -> bool {
    DEFAULT_GC_PRUNE_SUPERSEDED_INCREMENTAL
}
fn default_gc_prune_large_thirdparty() -> bool {
    DEFAULT_GC_PRUNE_LARGE_THIRDPARTY
}
fn default_gc_delete_stale_backups() -> bool {
    DEFAULT_GC_DELETE_STALE_BACKUPS
}
fn default_wrap_up_transcript_retention_days() -> u32 {
    DEFAULT_WRAP_UP_TRANSCRIPT_RETENTION_DAYS
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RetrievalConfig {
    #[serde(default)]
    pub mode: RetrievalMode,
    #[serde(default = "default_max_results")]
    pub default_max_results: usize,
    #[serde(default = "default_accepted_only")]
    pub accepted_only_by_default: bool,
    /// Ignored (decision 236); see `DEFAULT_INCLUDE_STALE`. Parsed so
    /// configs that pin it keep loading, never written back.
    #[serde(default = "default_include_stale", skip_serializing)]
    pub include_stale_by_default: bool,
    /// Age in days after which a fact is treated as stale by recall — never
    /// verified, or last verified more than this many days ago. Before
    /// retirement, eligible stale facts were ranked like fresh ones and
    /// flagged `stale: true`. That still holds for non-retired facts.
    /// Defaults to the established 90-day window
    /// (`DEFAULT_FACT_STALE_AFTER_DAYS`).
    #[serde(default = "default_fact_stale_after_days")]
    pub fact_stale_after_days: i64,
    /// Apply the bundled cross-encoder re-ranker (ms-marco-MiniLM-L-6-v2)
    /// to hybrid recall results. Decision 68 measured ~240 ms per recall at
    /// pool=20 and a ~17pp Recall@1 lift on memhub's own golden set.
    /// Ignored in fts mode. On by default; set to `false` to skip.
    #[serde(default = "default_use_reranker")]
    pub use_reranker: bool,
    /// Number of candidates to feed into the cross-encoder before the final
    /// truncate to `max_results`, taken from the vector-similarity and FTS
    /// rankings in turn. Only consulted when `use_reranker = true` and
    /// mode = hybrid.
    #[serde(default = "default_rerank_candidate_pool")]
    pub rerank_candidate_pool: usize,
    /// Most default-included doc chunks (plain recall with
    /// `include_docs_in_default`) that may enter the re-rank pool; the rest
    /// are not sent to the cross-encoder. Recall with explicit source types
    /// is never capped.
    #[serde(default = "default_rerank_doc_cap")]
    pub rerank_doc_cap: usize,
    /// When true, plain `memhub recall` (no `--source-type`) makes
    /// ingested doc chunks eligible for the default bundle, gated by
    /// `scoring.rerank_cutoff` like every other row. Before archiving this
    /// covered every doc; now archived docs are excluded in any scope.
    /// Off by default (decision 86);
    /// the first successful `memhub doc add` in a project flips this
    /// to true in that repo's `.memhub/config.toml`. Explicit
    /// `--source-type doc` recall is unaffected by this flag.
    #[serde(default = "default_include_docs_in_default")]
    pub include_docs_in_default: bool,
    /// Opt-in: append one JSON line per agent-facing recall (CLI and MCP) to
    /// `.memhub/recall_queries.jsonl`, in plaintext, to mine real queries for
    /// golden probes. Off by default; the file is never synced or rotated.
    #[serde(default)]
    pub log_queries: bool,
    #[serde(default)]
    pub scoring: RetrievalScoringConfig,
}

impl Default for RetrievalConfig {
    fn default() -> Self {
        Self {
            mode: RetrievalMode::default(),
            default_max_results: DEFAULT_RECALL_MAX_RESULTS,
            accepted_only_by_default: DEFAULT_ACCEPTED_ONLY,
            include_stale_by_default: DEFAULT_INCLUDE_STALE,
            fact_stale_after_days: DEFAULT_FACT_STALE_AFTER_DAYS,
            use_reranker: DEFAULT_USE_RERANKER,
            rerank_candidate_pool: DEFAULT_RERANK_CANDIDATE_POOL,
            rerank_doc_cap: DEFAULT_RERANK_DOC_CAP,
            include_docs_in_default: DEFAULT_INCLUDE_DOCS_IN_DEFAULT,
            log_queries: false,
            scoring: RetrievalScoringConfig::default(),
        }
    }
}

/// FTS weight in the code locator's (`memhub locate`) blended fusion
/// score (`[code_index] fts_weight`). Split from `[retrieval.scoring]
/// fts_weight` (R11, issue #73): locate and recall are different
/// indices over different content — code chunks vs.
/// facts/decisions/tasks/docs — that used to share one struct, so
/// tuning one silently retuned the other. Same numeric value as
/// `DEFAULT_FTS_WEIGHT` so an untouched install's locate ranking stays
/// byte-identical across the split.
pub const DEFAULT_CODE_INDEX_FTS_WEIGHT: f64 = 0.5;
/// Vector (cosine) weight in locate's fusion score, hybrid mode only.
/// Split from `[retrieval.scoring] vector_weight` — see
/// `DEFAULT_CODE_INDEX_FTS_WEIGHT`.
pub const DEFAULT_CODE_INDEX_VECTOR_WEIGHT: f64 = 0.5;
/// Multiplicative down-weight applied to locate fusion scores for
/// chunks under top-level `tests/`, `benches/`, or `examples/`
/// directories (task 85) — keeps non-implementation files from
/// out-ranking implementation files. Promoted from the hardcoded
/// `TEST_PATH_PENALTY` const in `code_index::locate` to `[code_index]
/// test_path_penalty` (R11, issue #73) with the same default (0.90) so
/// an untouched install's locate ranking is unaffected.
pub const DEFAULT_TEST_PATH_PENALTY: f64 = 0.90;

/// Code locator (`memhub locate`) scoring knobs, independent of
/// `[retrieval.scoring]` (R11 split, issue #73). Named `[code_index]` —
/// a top-level sibling of `[retrieval]`, not nested under it — because
/// the code index is a wholly separate on-disk store
/// (`.memhub/code_index.sqlite`, decision 107) from `project.sqlite`.
/// There is no stale/superseded/age-decay/min-rerank-score knob here: a
/// code chunk is either present in the index or it isn't, never
/// decayed, and locate's optional `--rerank` has no score floor (see
/// the `code_index::locate` module doc).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CodeIndexConfig {
    #[serde(default = "default_code_index_fts_weight")]
    pub fts_weight: f64,
    #[serde(default = "default_code_index_vector_weight")]
    pub vector_weight: f64,
    #[serde(default = "default_test_path_penalty")]
    pub test_path_penalty: f64,
}

impl Default for CodeIndexConfig {
    fn default() -> Self {
        Self {
            fts_weight: DEFAULT_CODE_INDEX_FTS_WEIGHT,
            vector_weight: DEFAULT_CODE_INDEX_VECTOR_WEIGHT,
            test_path_penalty: DEFAULT_TEST_PATH_PENALTY,
        }
    }
}

fn default_code_index_fts_weight() -> f64 {
    DEFAULT_CODE_INDEX_FTS_WEIGHT
}
fn default_code_index_vector_weight() -> f64 {
    DEFAULT_CODE_INDEX_VECTOR_WEIGHT
}
fn default_test_path_penalty() -> f64 {
    DEFAULT_TEST_PATH_PENALTY
}

/// Opt-in token-accounting config (decision 74). Off by default;
/// users opt in per machine via `memhub metrics enable`. Component A
/// (recall_proxy) is local arithmetic over recall responses; component
/// B (session_accounting) scrapes agent transcript JSONL for real
/// input/output/cache token totals. Before issue #493, first enable saved
/// the inferred Claude folder. Now an empty Claude setting means automatic
/// lookup from the current checkout on each use; nonempty overrides win.
/// Codex's directory is still detected and saved on first enable.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MetricsConfig {
    #[serde(default = "default_metrics_enabled")]
    pub enabled: bool,
    #[serde(default = "default_metrics_recall_proxy")]
    pub recall_proxy: bool,
    #[serde(default = "default_metrics_session_accounting")]
    pub session_accounting: bool,
    #[serde(default = "default_metrics_transcripts_dir")]
    pub claude_transcripts_dir: String,
    #[serde(default = "default_metrics_transcripts_dir")]
    pub codex_transcripts_dir: String,
    #[serde(default = "default_metrics_tokenizer")]
    pub tokenizer: String,
    #[serde(default = "default_metrics_retention_days")]
    pub retention_days: u32,
    /// Multiplier applied to every cl100k token estimate to approximate
    /// Anthropic's real tokenizer (task 63). `1.0` is uncalibrated;
    /// `memhub metrics calibrate` measures and writes back the ratio.
    /// Per-machine and never committed — calibration is a property of the
    /// local binary's tokenizer, not of the repo.
    #[serde(default = "default_metrics_calibration_factor")]
    pub calibration_factor: f64,
}

impl Default for MetricsConfig {
    fn default() -> Self {
        Self {
            enabled: DEFAULT_METRICS_ENABLED,
            recall_proxy: DEFAULT_METRICS_RECALL_PROXY,
            session_accounting: DEFAULT_METRICS_SESSION_ACCOUNTING,
            claude_transcripts_dir: String::new(),
            codex_transcripts_dir: String::new(),
            tokenizer: DEFAULT_METRICS_TOKENIZER.to_string(),
            retention_days: DEFAULT_METRICS_RETENTION_DAYS,
            calibration_factor: DEFAULT_METRICS_CALIBRATION_FACTOR,
        }
    }
}

/// Opt-in machine-global memory config (M9). Per-repo; off by default.
/// When `enabled`, recall in this repo merges hits from
/// `~/.memhub/global.sqlite` (tagged `scope: "global"`) and
/// `--global` writes / accepted global proposals are permitted.
/// Disabled or store-absent → recall for a query without variants is
/// byte-identical to pre-M9.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GlobalConfig {
    #[serde(default = "default_global_enabled")]
    pub enabled: bool,
}

impl Default for GlobalConfig {
    fn default() -> Self {
        Self {
            enabled: DEFAULT_GLOBAL_ENABLED,
        }
    }
}

/// Opt-in cross-machine Drive sync config (M10). Per-repo; off by
/// default. When `enabled`, the `memhub sync` family operates on local
/// files (snapshot/status/adopt/commit); an OS-level synced folder
/// (Google Drive for Desktop, or an rclone mount on Linux) moves the
/// snapshot between machines out of band. memhub never makes a network
/// call. Disabled → the `sync` subcommands refuse with a hint to run
/// `memhub sync enable`.
///
/// `project_id` overrides the git-remote-derived Drive folder identity
/// and is only needed for a repo with no git remote; empty means
/// "derive from the git remote URL". `drive_subpath` is a human-facing
/// hint for the skill (where under the user's Drive the memhub folder
/// lives); memhub does not read or resolve it — the agent does.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SyncConfig {
    #[serde(default = "default_sync_enabled")]
    pub enabled: bool,
    #[serde(default)]
    pub project_id: String,
    #[serde(default)]
    pub drive_subpath: String,
}

impl Default for SyncConfig {
    fn default() -> Self {
        Self {
            enabled: DEFAULT_SYNC_ENABLED,
            project_id: String::new(),
            drive_subpath: String::new(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RenderConfig {
    #[serde(default = "default_render_output_dir")]
    pub output_dir: String,
}

impl Default for RenderConfig {
    fn default() -> Self {
        Self {
            output_dir: default_render_output_dir(),
        }
    }
}

fn default_render_output_dir() -> String {
    DEFAULT_RENDER_OUTPUT_DIR.to_string()
}

/// MCP-only path confinement for the agent-facing `doc_add` tool
/// (Wave-0 F11, decision Q39). `mcp::doc_add_impl` canonicalizes the
/// agent-supplied path and accepts it only when it resolves under the
/// repo root or one of these entries, with the repo's `deny_list`
/// still applied on top. The CLI `memhub doc add` path is user-typed
/// and is NOT gated by this list — it stays unrestricted. Default
/// empty: an untouched install is pure repo-root confinement, byte-
/// identical to a config with no `[doc]` section at all.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct DocConfig {
    #[serde(default)]
    pub allowed_dirs: Vec<PathBuf>,
}

/// Opt-in config for `memhub audit md` (Wave 2 C5, issue #32 / decision
/// Q25): when `user_md_path` is set, the audit also size-checks that
/// user-global orientation file (e.g. `~/.claude/CLAUDE.md`) alongside
/// this repo's own `CLAUDE.md`. Empty string means "unset" (matching
/// the `sync`/`metrics` transcripts-dir convention elsewhere in this
/// struct) — `memhub audit md` never reads outside the repo unless this
/// is explicitly set. Per-machine: do NOT commit a real path back into
/// `.memhub/config.example.toml`.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct AuditConfig {
    #[serde(default)]
    pub user_md_path: String,
}

/// Opt-in gc hardening (Wave 5, U5/U8 — decision Q12/Q16). Every field
/// defaults to `false`/report-only so an untouched `.memhub/config.toml`
/// (or one with no `[gc]` section at all) behaves byte-identically to
/// pre-Wave-5 memhub. See `commands::gc` for what each flag actually
/// does; there is no CLI equivalent by design — these are deliberate,
/// persisted per-repo opt-ins, not one-off command-line switches.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GcConfig {
    /// U5(a): also prune superseded `target/<profile>/incremental/
    /// memhub-*` session dirs (decision Q12). Off by default — the
    /// original "no comparable disk win" rationale for excluding
    /// `incremental/` no longer holds, but reversing a shipped
    /// exclusion stays an explicit, narrow opt-in rather than a
    /// unilateral default flip.
    #[serde(default = "default_gc_prune_superseded_incremental")]
    pub prune_superseded_incremental: bool,
    /// U5(b): also prune large (>= 100 MB per hash) multi-hash
    /// third-party `deps/` artifacts, e.g. `ort_sys` (decision Q12).
    /// Narrowly opt-in and size-gated — see `commands::gc`'s
    /// `LARGE_THIRDPARTY_THRESHOLD_BYTES`.
    #[serde(default = "default_gc_prune_large_thirdparty")]
    pub prune_large_thirdparty: bool,
    /// U8: actually delete `.memhub/backups/{rendered,markdown}` files
    /// beyond the newest 20 (decision Q16). Off = report-only, gc's
    /// long-standing default posture. Never applies to the legacy
    /// `project.sqlite.k9-bootstrap-backup`, which is only ever
    /// reported, nor to `backups/sync/`, `backups/import/` or
    /// `backups/migrations/`, which are already single-slot (before issue
    /// #405 only `backups/sync/` existed).
    #[serde(default = "default_gc_delete_stale_backups")]
    pub delete_stale_backups: bool,
}

impl Default for GcConfig {
    fn default() -> Self {
        Self {
            prune_superseded_incremental: DEFAULT_GC_PRUNE_SUPERSEDED_INCREMENTAL,
            prune_large_thirdparty: DEFAULT_GC_PRUNE_LARGE_THIRDPARTY,
            delete_stale_backups: DEFAULT_GC_DELETE_STALE_BACKUPS,
        }
    }
}

/// Wrap-up policy verbosity (Wave 6 W1/W2, issue #95 / decision Q7).
/// Governs how much a `/wrap-up` session drafts and writes, from the
/// bare continuity floor (`minimal`) up through named transcript
/// archiving (`transcript`). See `commands::wrapup_policy` for the full
/// rendered instructions per level; `memhub wrapup-policy` is the
/// read-only command that renders them.
///
/// This is a repo-policy field, seeded with a real value in the
/// tracked `.memhub/config.example.toml` (Q7's "verbosity is a repo
/// baseline") — unlike `metrics.enabled` / `global.enabled` /
/// `sync.enabled`, which are per-install opt-ins with no shared
/// baseline at all, every machine should start out at the same level
/// by default. The one deliberate exception is `transcript`: Q7 rules
/// it a per-machine opt-in on top of that baseline, so a machine may
/// locally raise its own `.memhub/config.toml` to `transcript` without
/// that being drift — see the `wrap_up.verbosity` exclusion note above
/// `doctor::BASELINE_FIELDS`. The canonical baseline seeded in
/// `config.example.toml` must never be `transcript` itself.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum WrapUpVerbosity {
    /// `state set` (currently building / next up) + task closures only
    /// — the floor that keeps turn-1 `PROJECT.md` continuity working.
    /// No decisions, facts, pending-write triage, session note, or
    /// architecture check are drafted at this level.
    Minimal,
    /// memhub's original `/wrap-up` flow, unchanged: state, decisions,
    /// backlog changes, facts, pending-write triage, a short session
    /// note, opportunistic architecture drift, and stale-fact
    /// re-verify candidates. See `templates/skills/claude/wrap-up.md`,
    /// `templates/skills/codex/wrap-up/SKILL.md`, and
    /// `templates/skills/opencode/wrap-up/`.
    #[default]
    Standard,
    /// `standard`, with the decision `--summary` field (decision 72's
    /// natural-language paraphrase) promoted from optional to
    /// mandatory whenever a decision is drafted, plus the
    /// architecture-drift check and pending-write triage promoted from
    /// conditional to always-run, and a richer (not two-to-four-
    /// sentence) session note. Facts have no `--summary` field to
    /// promote (decision 72 is decisions-only); the fact item is
    /// unchanged from `standard`.
    Full,
    /// `full` + a named transcript-archive step. The archiver itself is
    /// tracked separately (issue #96 / W3); this level only needs to
    /// exist and name the step — `memhub wrapup-policy` renders
    /// gracefully whether or not the archiver is implemented yet.
    Transcript,
}

impl WrapUpVerbosity {
    pub fn as_str(&self) -> &'static str {
        match self {
            WrapUpVerbosity::Minimal => "minimal",
            WrapUpVerbosity::Standard => "standard",
            WrapUpVerbosity::Full => "full",
            WrapUpVerbosity::Transcript => "transcript",
        }
    }
}

/// Wrap-up policy config (Wave 6 W1, issue #95). See `WrapUpVerbosity`
/// for the level semantics and the Q7 baseline-vs-per-machine ruling.
///
/// `transcript_retention_days` (Wave 6 W3, issue #96) is the retention
/// horizon for the `transcript`-level archiver. Unlike `verbosity` (a
/// per-machine opt-in that doctor deliberately does NOT baseline-check),
/// the retention horizon is a genuine repo-wide policy baseline seeded in
/// `config.example.toml` and drift-checked in `doctor::BASELINE_FIELDS`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WrapUpConfig {
    #[serde(default)]
    pub verbosity: WrapUpVerbosity,
    #[serde(default = "default_wrap_up_transcript_retention_days")]
    pub transcript_retention_days: u32,
}

impl Default for WrapUpConfig {
    fn default() -> Self {
        Self {
            verbosity: WrapUpVerbosity::default(),
            transcript_retention_days: DEFAULT_WRAP_UP_TRANSCRIPT_RETENTION_DAYS,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProjectConfig {
    pub project_name: String,
    pub log_level: String,
    #[serde(default)]
    pub deny_list: DenyList,
    #[serde(default)]
    pub render: RenderConfig,
    #[serde(default)]
    pub retrieval: RetrievalConfig,
    #[serde(default)]
    pub code_index: CodeIndexConfig,
    #[serde(default)]
    pub metrics: MetricsConfig,
    #[serde(default)]
    pub global: GlobalConfig,
    #[serde(default)]
    pub sync: SyncConfig,
    #[serde(default)]
    pub doc: DocConfig,
    #[serde(default)]
    pub audit: AuditConfig,
    #[serde(default)]
    pub gc: GcConfig,
    #[serde(default)]
    pub wrap_up: WrapUpConfig,
}

impl ProjectConfig {
    pub fn default_for_repo_name(repo_name: &str) -> Self {
        Self {
            project_name: repo_name.to_string(),
            log_level: "info".to_string(),
            deny_list: DenyList::default(),
            render: RenderConfig::default(),
            retrieval: RetrievalConfig::default(),
            code_index: CodeIndexConfig::default(),
            metrics: MetricsConfig::default(),
            global: GlobalConfig::default(),
            sync: SyncConfig::default(),
            doc: DocConfig::default(),
            audit: AuditConfig::default(),
            gc: GcConfig::default(),
            wrap_up: WrapUpConfig::default(),
        }
    }

    pub fn load(path: &Path) -> Result<Self> {
        let raw = fs::read_to_string(path)?;
        Ok(toml::from_str(&raw)?)
    }

    pub fn save(&self, path: &Path) -> Result<()> {
        let raw = toml::to_string_pretty(self)?;
        fs::write(path, raw)?;
        Ok(())
    }
}
