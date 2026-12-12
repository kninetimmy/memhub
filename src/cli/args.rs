use std::path::PathBuf;

use clap::{Parser, Subcommand, ValueEnum};

use crate::code_index;
use crate::commands;
use crate::commands::narrative::DEFAULT_HISTORY_LIMIT;
use crate::config::RetrievalMode;
use crate::mcp::ServerProfile;
use crate::retrieval::SourceType;

#[derive(Debug, Parser)]
#[command(
    name = "memhub",
    version,
    about = "Local-first project memory for Codex and Claude Code."
)]
pub struct Cli {
    #[command(subcommand)]
    pub command: TopLevelCommand,
}

#[derive(Debug, Subcommand)]
pub enum TopLevelCommand {
    Init {
        #[arg(long, value_name = "PATH")]
        from_backup: Option<PathBuf>,
        #[arg(long)]
        json: bool,
    },
    Status {
        #[arg(long)]
        json: bool,
    },
    /// One read-only health command across project / config / DB
    /// integrity / retrieval-metrics / integrations. Absorbs
    /// `/check-init`. Exit 0 unless an `error`-level check fires;
    /// `--strict` additionally fails on any `warn`. Writes to no table;
    /// no MCP tool.
    Doctor {
        #[arg(long)]
        json: bool,
        /// Promote `warn` to a failing exit code (still 1, never 2).
        #[arg(long)]
        strict: bool,
    },
    Stats {
        #[arg(long, value_enum, default_value_t = StatsWindowArg::ThirtyDays)]
        window: StatsWindowArg,
        #[arg(long)]
        json: bool,
    },
    Serve {
        /// MCP tool profile. `full` is the compatible default;
        /// `lookup-only` exposes only status, recall, get_row, and locate.
        #[arg(long, value_enum, default_value_t = ServerProfile::Full)]
        profile: ServerProfile,
        /// Launch-fixed project root that owns `.memhub/project.sqlite`
        /// and `.memhub/config.toml`. Must be paired with `--code-root`.
        #[arg(long, value_name = "PATH", requires = "code_root")]
        memory_root: Option<PathBuf>,
        /// Launch-fixed Git checkout whose tracked source and independent
        /// `.memhub/code_index.sqlite` are used by MCP locate.
        #[arg(long, value_name = "PATH", requires = "memory_root")]
        code_root: Option<PathBuf>,
    },
    IngestGit {
        #[arg(long)]
        since: Option<String>,
    },
    Search {
        query: String,
        #[arg(long, default_value_t = 10)]
        limit: usize,
    },
    Fact {
        #[command(subcommand)]
        command: FactCommand,
    },
    Decision {
        #[command(subcommand)]
        command: DecisionCommand,
    },
    Task {
        #[command(subcommand)]
        command: TaskCommand,
    },
    /// Ingest and manage external reference documents (opt-in to recall).
    Doc {
        #[command(subcommand)]
        command: DocCommand,
    },
    Command {
        #[command(subcommand)]
        command: CommandCommand,
    },
    Export {
        path: PathBuf,
    },
    Import {
        path: PathBuf,
        #[arg(long)]
        force: bool,
    },
    Review {
        #[command(subcommand)]
        command: ReviewCommand,
    },
    /// Review and act on repo-local cleanup candidates.
    Prune {
        #[command(subcommand)]
        command: PruneCommand,
    },
    Note {
        #[command(subcommand)]
        command: NoteCommand,
    },
    State {
        #[command(subcommand)]
        command: NarrativeCommand,
    },
    Arch {
        #[command(subcommand)]
        command: NarrativeCommand,
    },
    Render {
        #[arg(long)]
        actor: Option<String>,
    },
    Index {
        #[command(subcommand)]
        command: IndexCommand,
    },
    #[cfg(feature = "metrics")]
    Metrics {
        #[command(subcommand)]
        command: MetricsCommand,
    },
    /// Machine-global memory: opt this repo in/out and inspect the
    /// shared `~/.memhub/global.sqlite` store (M9).
    Global {
        #[command(subcommand)]
        command: GlobalCommand,
    },
    /// Rebuild and replace the memhub executable on PATH, then migrate
    /// each known repo DB and the global store. Run from the source repo.
    Upgrade {
        /// Also include (and remember) this repo root even if memhub has
        /// never opened it. Repeatable. The registry bootstrap hatch.
        #[arg(long, value_name = "PATH")]
        also: Vec<PathBuf>,
        /// Report what would happen - no executable replacement or
        /// migration.
        #[arg(long)]
        dry_run: bool,
        /// Approve replacing the PATH executable when it differs from Cargo's.
        #[arg(long)]
        yes: bool,
        /// Skip resyncing installed agent skill wrappers
        /// (`~/.claude/commands/`, `~/.codex/skills/`,
        /// `~/.config/opencode/skills/`, `~/.config/opencode/commands/`)
        /// from `templates/skills/`. The binary + DB migrate still run.
        #[arg(long)]
        no_skills: bool,
        /// Skip the `target/` build-artifact GC step (see `memhub gc`).
        /// The binary + DB migrate still run.
        #[arg(long)]
        no_gc: bool,
        /// Skip installing the `memhub hook session-start` SessionStart
        /// entry into `~/.claude/settings.json` and `~/.codex/hooks.json`.
        /// The binary + DB migrate still run.
        #[arg(long)]
        no_hooks: bool,
        /// Skip the read-only per-repo prune summary.
        #[arg(long)]
        no_prune_scan: bool,
        /// Internal: set on the private fresh build to run only the
        /// migrate + verify pass after checking the PATH executable.
        #[arg(long, hide = true)]
        finish: bool,
        /// Internal: set on the Windows staged temp copy so it runs the
        /// real orchestration instead of recursing into another stage.
        #[arg(long, hide = true)]
        staged: bool,
        /// Windows only: permit the staged self-relaunch when no TTY is
        /// attached (CI/scripts). The invoking shell will receive exit
        /// code 3 (handed off; result pending) — poll `memhub upgrade
        /// --verify-last`, or read the final `memhub upgrade:` line.
        #[arg(long)]
        allow_self_stage: bool,
        /// Report the outcome of the most recent `memhub upgrade` from
        /// ~/.memhub/last_upgrade.json and exit 0 (ok) / 1 (failed or no
        /// record) / 3 (handed off, still pending). Does not rebuild;
        /// useful after a staged Windows run whose shell only saw exit 3.
        #[arg(long)]
        verify_last: bool,
        #[arg(long)]
        json: bool,
    },
    /// Cross-machine Drive sync (M10). memhub stays offline; these
    /// commands operate on local files inside an OS-level synced folder
    /// (Google Drive for Desktop, or an rclone mount on Linux), which
    /// moves the snapshot between your machines. Opt in per repo with
    /// `memhub sync enable`.
    Sync {
        #[command(subcommand)]
        command: SyncCommand,
    },
    /// Internal: entry points run by agent-CLI hooks that `memhub upgrade`
    /// installs. Hidden from `--help`.
    #[command(hide = true)]
    Hook {
        #[command(subcommand)]
        command: HookCommand,
    },
    /// Reclaim disk by deleting superseded build artifacts in this
    /// repo's `target/` (Cargo never garbage-collects old hashes).
    /// Keeps only the newest build set of memhub-owned artifacts;
    /// third-party dependency rlibs are never touched. Also auto-runs
    /// inside `memhub upgrade`.
    Gc {
        /// Report what would be freed without deleting anything.
        #[arg(long)]
        dry_run: bool,
        #[arg(long)]
        json: bool,
    },
    Recall {
        query: String,
        #[arg(long, value_enum, value_name = "TYPE")]
        source_type: Vec<RecallSourceTypeArg>,
        #[arg(long, value_name = "N")]
        max_results: Option<usize>,
        #[arg(long, value_enum)]
        mode: Option<RecallModeArg>,
        /// Accepted and ignored. Staleness still only flags eligible facts
        /// as `stale`; unlike before, retired facts cannot surface at all.
        #[arg(long)]
        include_stale: bool,
        /// Keep only rows whose source is `user` or `user+agent:<id>`.
        /// Tasks, architecture sections and session notes carry no such
        /// source, so they are never returned with this flag.
        #[arg(long)]
        accepted_only: bool,
        /// Disable the cross-encoder re-ranker for this call. By default
        /// the value of `[retrieval] use_reranker` is honored; this flag
        /// forces the re-ranker off without touching config.
        #[arg(long)]
        no_rerank: bool,
        /// Override `[retrieval.scoring] rerank_cutoff` for this call: rows
        /// whose re-ranker score is below it are not returned. Ignored in
        /// fts mode and when the re-ranker is off. `--min-rerank-score` is
        /// an accepted alias.
        #[arg(
            long,
            value_name = "F",
            allow_negative_numbers = true,
            alias = "min-rerank-score"
        )]
        rerank_cutoff: Option<f32>,
        /// An extra phrasing of the same question (repeatable, at most 4,
        /// none blank), for example a keyword form or an answer-shaped
        /// sentence. Rows any phrasing finds join the candidate pool; the
        /// re-ranker and the cutoff score each row against QUERY or, for a
        /// two-question query, its best part, never a variant.
        #[arg(long, value_name = "TEXT")]
        variant: Vec<String>,
        /// Report how many candidate rows were dropped, demoted or cut,
        /// per reason, to diagnose an empty or thin result.
        #[arg(long)]
        explain: bool,
        /// Include each hit's full stored text (`body` in JSON) instead of
        /// only its first 300 characters.
        #[arg(long)]
        full: bool,
        #[arg(long)]
        json: bool,
    },
    /// Print one row's full stored text, by the source type, id and scope a
    /// recall hit reports (for example `memhub get-row decision 12`).
    /// Read-only.
    GetRow {
        /// fact, decision, task, doc_chunk (or doc), note, or arch_section
        /// (or arch).
        source_type: String,
        id: i64,
        /// `repo` (default) or `global`.
        #[arg(long, default_value = "repo")]
        scope: String,
        #[arg(long)]
        json: bool,
    },
    Eval {
        #[command(subcommand)]
        command: EvalCommand,
    },
    /// Locate code by meaning: blend FTS + vector over the sibling code
    /// index and return ranked `path:line-range` breadcrumbs with snippets
    /// (M11). Refreshes the index to the working tree first, unless
    /// `--no-refresh` is passed. Read-only — never returns full files,
    /// never edits.
    Locate {
        query: String,
        #[arg(long, default_value_t = code_index::locate::DEFAULT_LOCATE_LIMIT)]
        limit: usize,
        /// Apply the bundled cross-encoder re-ranker over the candidate
        /// pool. Off by default: fusion (reranker off) is the default and
        /// wins Recall@3, while `--rerank` wins single-best-guess Recall@1
        /// (decisions 122/123).
        #[arg(long)]
        rerank: bool,
        /// Skip the pre-query freshness pass (`git ls-files` + per-file
        /// stat, plus resolving `HEAD`) and query the index exactly as it
        /// last stood. Stale-by-choice: an explicit opt-in for tight
        /// repeat-locate loops on a warm index where sub-100ms matters
        /// more than picking up edits since the last refresh. Default
        /// behavior (refresh every call) is unchanged without this flag.
        #[arg(long)]
        no_refresh: bool,
        #[arg(long)]
        json: bool,
    },
    /// Manage the sibling code index at `.memhub/code_index.sqlite`
    /// (M11). It is gitignored, never exported, never synced, never read
    /// by recall.
    Code {
        #[command(subcommand)]
        command: CodeCommand,
    },
    /// Read-only linter over the repo's root memory files (Wave 2 C5,
    /// issue #32).
    Audit {
        #[command(subcommand)]
        command: AuditCommand,
    },
    /// Render the full `/wrap-up` policy text for the resolved
    /// `[wrap_up] verbosity` level (Wave 6 W1+W2, issue #95). Read-only:
    /// no DB writes, and no `project.sqlite` open at all — verbosity is
    /// a config-only value.
    WrapupPolicy {
        #[arg(long)]
        json: bool,
    },
    /// Archive a session's RAW transcript into `.memhub/transcripts/` with
    /// a pointer row (Wave 6 W3, issue #96). Claude/Codex keep their
    /// `.jsonl.zst` format; OpenCode complete exports use `.json.zst` (issue
    /// #214). Per-machine opt-in behind `[wrap_up] verbosity =
    /// "transcript"`. The archive is UNREDACTED, so archiving requires an
    /// explicit `--yes` and refuses on a non-TTY without it. Transcripts are
    /// never embedded, recalled, or exported.
    Transcript {
        #[command(subcommand)]
        command: TranscriptCommand,
    },
}

/// Agent selector for `memhub transcript archive`. Before issue #214 only
/// Claude/Codex filesystem transcripts were accepted; now OpenCode uses its
/// complete local session-export API without becoming a metrics source.
#[derive(Debug, Clone, Copy, ValueEnum)]
pub enum TranscriptAgentArg {
    Claude,
    Codex,
    #[value(name = "opencode")]
    OpenCode,
}

impl TranscriptAgentArg {
    pub fn to_agent(self) -> commands::transcript::Agent {
        match self {
            TranscriptAgentArg::Claude => commands::transcript::Agent::Claude,
            TranscriptAgentArg::Codex => commands::transcript::Agent::Codex,
            TranscriptAgentArg::OpenCode => commands::transcript::Agent::OpenCode,
        }
    }
}

#[derive(Debug, Subcommand)]
pub enum TranscriptCommand {
    /// Show configured/current Claude folders and offer a confirmed return
    /// from an old conventional folder to automatic discovery. No sessions move.
    Discover {
        /// Confirm the return to automatic discovery without prompting.
        #[arg(long)]
        yes: bool,
        #[arg(long)]
        json: bool,
    },
    /// Copy/export the complete session to a compressed archive under
    /// `.memhub/`.
    Archive {
        /// Which agent's transcript directory + session-id convention to
        /// use.
        #[arg(long, value_enum, value_name = "AGENT")]
        agent: TranscriptAgentArg,
        /// Session id to archive. Claude: the transcript file stem (the
        /// session UUID). Codex: `codex:<uuid>` (a bare uuid is accepted
        /// and prefixed). OpenCode: the verified current session id.
        #[arg(long, value_name = "ID")]
        session_id: String,
        /// Required to actually archive — the copy is UNREDACTED. Without
        /// it, memhub prompts on an interactive terminal and refuses
        /// (fails closed) on a non-TTY.
        #[arg(long)]
        yes: bool,
        #[arg(long)]
        json: bool,
    },
}

#[derive(Debug, Subcommand)]
pub enum AuditCommand {
    /// Check `CLAUDE.md` / `AGENTS.md` for drift and bloat: token-budget
    /// size, `AGENTS.md == generate_agents_md(CLAUDE.md)` parity, the
    /// managed-block pointer, and the N4 keystone phrases. Exit 0 by
    /// default (findings printed either way); `--strict` exits 1 iff at
    /// least one finding fired. Read-only: no DB writes.
    Md {
        #[arg(long)]
        json: bool,
        /// Exit nonzero if any finding fired (severity is not
        /// distinguished for this purpose — any finding counts).
        #[arg(long)]
        strict: bool,
    },
}

#[derive(Debug, Subcommand)]
pub enum CodeCommand {
    /// Bring the index in line with the working tree (lazy staleness diff).
    /// `--rebuild` drops and rebuilds the whole index from scratch.
    Index {
        /// Drop the sibling DB and rebuild every chunk from scratch.
        #[arg(long)]
        rebuild: bool,
        #[arg(long)]
        json: bool,
    },
    /// Show index counts, schema version, and HEAD staleness. Read-only;
    /// never creates the index.
    Status {
        #[arg(long)]
        json: bool,
    },
    /// Delete the sibling code index. It is a regenerable cache, so this is
    /// a wipe, not data loss — rebuild with `memhub code index`.
    Rm {
        #[arg(long)]
        json: bool,
    },
}

#[derive(Debug, Subcommand)]
pub enum EvalCommand {
    Retrieval {
        #[arg(long, value_name = "PATH")]
        golden: Option<PathBuf>,
        #[arg(long, default_value_t = commands::eval::DEFAULT_K)]
        k: usize,
        #[arg(long, value_enum)]
        mode: Option<RecallModeArg>,
        /// Disable the cross-encoder re-ranker for every query in this
        /// eval run. Use for A/B comparisons against the rerank-on baseline.
        #[arg(long)]
        no_rerank: bool,
        /// Override `[retrieval.scoring] rerank_cutoff` for every query in
        /// this eval run, to sweep the cutoff. Ignored when mode resolves
        /// to fts or when the re-ranker is disabled. `--min-rerank-score`
        /// is an accepted alias.
        #[arg(
            long,
            value_name = "F",
            allow_negative_numbers = true,
            alias = "min-rerank-score"
        )]
        rerank_cutoff: Option<f32>,
        /// Ignore the `variants` a golden-set query carries and run its main
        /// query alone. Use for the A/B baseline against a with-variants run.
        #[arg(long)]
        no_variants: bool,
        #[arg(long)]
        json: bool,
    },
    /// Compare two saved `memhub eval retrieval --json` runs query by query:
    /// per-query wins and losses for rank-1 and found@K with exact two-sided
    /// McNemar p-values. Compares saved output (not config flags), so it also
    /// judges code changes: save run A with the old binary, run B with the
    /// new one, same golden set and K. Read-only.
    Compare {
        /// Saved `eval retrieval --json` output for run A (the baseline).
        #[arg(value_name = "A")]
        a: PathBuf,
        /// Saved `eval retrieval --json` output for run B (the candidate).
        #[arg(value_name = "B")]
        b: PathBuf,
        #[arg(long)]
        json: bool,
    },
    /// Recall@1/@K harness for the M11 code locator over the sibling code
    /// index (task 65, decision 107). A/B the cross-encoder reranker on code
    /// against FTS+vector fusion: run once plain, once with `--rerank`.
    Locate {
        /// Code golden set (defaults to tests/code_locate_golden.json).
        #[arg(long, value_name = "PATH")]
        golden: Option<PathBuf>,
        #[arg(long, default_value_t = commands::eval::DEFAULT_K)]
        k: usize,
        /// Run the bundled cross-encoder reranker over the candidate pool.
        /// Off by default (mirrors `memhub locate`); the whole point of this
        /// harness is to measure whether flipping it on helps on code.
        #[arg(long)]
        rerank: bool,
        /// Harness-side cross-encoder floor: drop returned hits whose rerank
        /// logit is below this before scoring. Ignored without `--rerank`.
        /// Sweep it to decide whether locate needs a nonsense-rejection floor.
        #[arg(long, value_name = "F", allow_negative_numbers = true)]
        min_rerank_score: Option<f32>,
        #[arg(long)]
        json: bool,
    },
    /// Check that recall finds this repository's own rows: samples facts,
    /// decisions, tasks, doc chunks and architecture sections, queries
    /// recall with each row's title and a passage of its own text, and
    /// reports how many came back first and within the top 3, plus the
    /// misses. Adds or changes no rows (like every command, it runs
    /// maintenance-on-open); the same database draws the same sample.
    ///
    /// Before lifecycle states, any non-superseded fact and any doc chunk
    /// could be sampled; now retired facts and archived chunks are skipped.
    SelfCheck {
        /// Rows sampled per type.
        #[arg(long, default_value_t = commands::self_check::DEFAULT_SAMPLE)]
        sample: usize,
        #[arg(long)]
        json: bool,
    },
}

#[cfg(feature = "metrics")]
#[derive(Debug, Subcommand)]
pub enum MetricsCommand {
    /// Show token-accounting status: config, DB counts, recent sessions.
    Status {
        #[arg(long)]
        json: bool,
    },
    /// Enable token accounting. An empty Claude folder setting uses
    /// automatic discovery from the current checkout on each invocation.
    Enable {
        #[arg(long)]
        json: bool,
    },
    /// Disable the token-accounting subsystem.
    Disable {
        #[arg(long)]
        json: bool,
    },
    /// Force a transcript scrape + reconcile + prune pass and report counts.
    Rescan {
        #[arg(long)]
        json: bool,
    },
    /// Explicitly run the retention pruner and report how many rows were
    /// deleted.
    Prune {
        #[arg(long)]
        json: bool,
    },
    /// Calibrate the cl100k token estimate against Anthropic's real
    /// tokenizer (one-time; the only command that uses the network).
    /// Reads ANTHROPIC_API_KEY from the environment and sends a fixed
    /// bundled corpus — never your project's content — to count_tokens.
    Calibrate {
        /// Model id for the count_tokens request (default: a current
        /// Claude model; the tokenizer is shared across the family).
        #[arg(long)]
        model: Option<String>,
        #[arg(long)]
        json: bool,
    },
}

#[derive(Debug, Subcommand)]
pub enum GlobalCommand {
    /// Opt this repo into machine-global memory; create the store on
    /// first enable anywhere on the machine.
    Enable {
        #[arg(long)]
        json: bool,
    },
    /// Opt this repo back out. Non-destructive; the store is kept.
    Disable {
        #[arg(long)]
        json: bool,
    },
    /// Show enablement, store path, schema version, and row counts.
    Status {
        #[arg(long)]
        json: bool,
    },
}

#[derive(Debug, Subcommand)]
pub enum HookCommand {
    /// Print this repo's rendered PROJECT.md to stdout; print nothing
    /// (exit 0) when there is none to print.
    SessionStart,
}

/// Cross-machine Drive sync (M10). All subcommands operate on **local
/// files only** — an OS-level synced folder (Drive for Desktop / rclone
/// mount) moves the snapshot between machines out of band.
#[derive(Debug, Subcommand)]
pub enum SyncCommand {
    /// Write a consistent single-file DB snapshot + manifest.json into
    /// the given directory (typically inside the synced folder, which
    /// carries it to your other machines).
    Snapshot {
        /// Output directory; `project.sqlite` and `manifest.json` are
        /// written inside it. Omit to use the canonical
        /// `<drive_subpath>/memhub/<project_id>` from config.
        out_dir: Option<PathBuf>,
        /// Overwrite the remote even when it is drive-ahead of or
        /// diverged from local (last-writer-wins). Without it a push
        /// refuses rather than clobber distinct remote state.
        #[arg(long)]
        force: bool,
        #[arg(long)]
        json: bool,
    },
    /// Opt this repo into cross-machine sync.
    Enable {
        #[arg(long)]
        json: bool,
    },
    /// Opt this repo back out. Non-destructive.
    Disable {
        #[arg(long)]
        json: bool,
    },
    /// Show enablement, the Drive-folder project id, local logical
    /// version, and the last-sync marker. No Drive comparison.
    Status {
        #[arg(long)]
        json: bool,
    },
    /// Compare the local DB against the Drive-synced snapshot and
    /// report the baseline-relative verdict (up-to-date / local-ahead /
    /// drive-ahead / diverged). Reads only the manifest. Counters do not
    /// prove ancestry; independent histories with higher counters are not
    /// detected, so drive-ahead is not a guaranteed safe fast-forward.
    Check {
        /// Directory holding the downloaded `project.sqlite` +
        /// `manifest.json` (or a path to `manifest.json`). Omit to use
        /// the canonical `<drive_subpath>/memhub/<project_id>` from config.
        remote: Option<PathBuf>,
        /// Print per-table divergence detail (added/updated counts, plus
        /// changed fact/decision/task titles) for both sides since the
        /// recorded sync baseline, or explain why that cutoff is
        /// incompatible. An available audit diff is not proof of complete
        /// reconciliation. Strictly read-only: opens the remote
        /// snapshot read-only and never touches the local DB, marker, or
        /// remote dir.
        #[arg(long)]
        diff: bool,
        #[arg(long)]
        json: bool,
    },
    /// Replace the local DB with the Drive-synced snapshot. Requires
    /// `--yes`; refuses on project-id mismatch, a newer snapshot
    /// schema, or a checksum that disagrees with the manifest.
    Adopt {
        /// Directory holding the downloaded `project.sqlite` +
        /// `manifest.json` (or a path to `manifest.json`). Omit to use
        /// the canonical `<drive_subpath>/memhub/<project_id>` from config.
        remote: Option<PathBuf>,
        /// Confirm the destructive overwrite of the local DB.
        #[arg(long)]
        yes: bool,
        #[arg(long)]
        json: bool,
    },
    /// Record that the local DB now equals a just-pushed snapshot, so
    /// the next `status` reads up-to-date. Call after a successful
    /// push (snapshot written into the synced folder).
    Commit {
        /// Directory holding the pushed `project.sqlite` +
        /// `manifest.json` (or a path to `manifest.json`). Omit to use
        /// the canonical `<drive_subpath>/memhub/<project_id>` from config.
        remote: Option<PathBuf>,
        #[arg(long)]
        json: bool,
    },
}

#[derive(Debug, Subcommand)]
pub enum IndexCommand {
    Status {
        #[arg(long)]
        json: bool,
    },
    Rebuild {
        #[arg(long)]
        json: bool,
        #[arg(long)]
        actor: Option<String>,
    },
}

#[derive(Debug, Clone, ValueEnum)]
pub enum RecallSourceTypeArg {
    Fact,
    Decision,
    Task,
    Doc,
    Note,
    /// Sections of the latest architecture narrative (`memhub arch set`).
    Arch,
}

impl RecallSourceTypeArg {
    pub(crate) fn to_source_type(&self) -> SourceType {
        match self {
            Self::Fact => SourceType::Fact,
            Self::Decision => SourceType::Decision,
            Self::Task => SourceType::Task,
            Self::Doc => SourceType::DocChunk,
            Self::Note => SourceType::Note,
            Self::Arch => SourceType::ArchSection,
        }
    }
}

#[derive(Debug, Clone, ValueEnum)]
pub enum RecallModeArg {
    Fts,
    Hybrid,
}

impl RecallModeArg {
    pub(crate) fn to_mode(&self) -> RetrievalMode {
        match self {
            Self::Fts => RetrievalMode::Fts,
            Self::Hybrid => RetrievalMode::Hybrid,
        }
    }
}

#[derive(Debug, Subcommand)]
pub enum NarrativeCommand {
    Set {
        body: Option<String>,
        #[arg(long, value_name = "PATH")]
        from_file: Option<PathBuf>,
        #[arg(long)]
        json: bool,
        #[arg(long)]
        actor: Option<String>,
    },
    Show {
        #[arg(long)]
        json: bool,
    },
    History {
        #[arg(long, default_value_t = DEFAULT_HISTORY_LIMIT)]
        limit: usize,
        #[arg(long)]
        json: bool,
    },
}

#[derive(Debug, Subcommand)]
pub enum NoteCommand {
    Add {
        text: Option<String>,
        #[arg(long, value_name = "PATH")]
        from_file: Option<PathBuf>,
        #[arg(long)]
        session_id: Option<String>,
        #[arg(long)]
        agent_id: Option<String>,
        #[arg(long)]
        provider_id: Option<String>,
        #[arg(long)]
        model_id: Option<String>,
        #[arg(long)]
        variant: Option<String>,
        #[arg(long)]
        json: bool,
        #[arg(long)]
        actor: Option<String>,
    },
    List {
        #[arg(long, default_value_t = 25)]
        limit: usize,
        #[arg(long)]
        actor: Option<String>,
        #[arg(long, value_name = "DAYS")]
        since_days: Option<i64>,
        #[arg(long)]
        json: bool,
    },
}

#[derive(Debug, Clone, ValueEnum)]
pub enum StatsWindowArg {
    #[value(name = "7d")]
    SevenDays,
    #[value(name = "30d")]
    ThirtyDays,
    #[value(name = "90d")]
    NinetyDays,
    #[value(name = "all")]
    All,
}

impl StatsWindowArg {
    pub(crate) fn to_window(&self) -> commands::stats::StatsWindow {
        match self {
            Self::SevenDays => commands::stats::StatsWindow::Days(7),
            Self::ThirtyDays => commands::stats::StatsWindow::Days(30),
            Self::NinetyDays => commands::stats::StatsWindow::Days(90),
            Self::All => commands::stats::StatsWindow::All,
        }
    }
}

#[derive(Debug, Clone, ValueEnum)]
pub enum PendingStatus {
    Pending,
    Accepted,
    Rejected,
    Expired,
    All,
}

impl PendingStatus {
    pub(crate) fn as_filter(&self) -> Option<&'static str> {
        match self {
            Self::Pending => Some("pending"),
            Self::Accepted => Some("accepted"),
            Self::Rejected => Some("rejected"),
            Self::Expired => Some("expired"),
            Self::All => None,
        }
    }
}

#[derive(Debug, Subcommand)]
pub enum ReviewCommand {
    List {
        #[arg(long, value_enum, default_value_t = PendingStatus::Pending)]
        status: PendingStatus,
        #[arg(long, default_value_t = 25)]
        limit: usize,
        #[arg(long)]
        json: bool,
    },
    Show {
        id: i64,
        #[arg(long)]
        json: bool,
    },
    /// Accept a pending write.
    ///
    /// For repo proposals, different-key fact similarity only warns and
    /// creates no supersession link. A different value for an active fact's
    /// key or a similar existing decision still blocks a plain accept.
    Accept {
        id: i64,
        #[arg(long)]
        json: bool,
        #[arg(long)]
        actor: Option<String>,
        /// Link the named repo row to this replacement as before (fact id or
        /// key, or numeric decision id). This supersedes, not retires, a fact.
        /// A fact cannot supersede itself.
        #[arg(long)]
        supersede: Option<String>,
        /// Skip repo overwrite and similarity checks as before. A same-key
        /// overwrite logs the prior value; a retired key now refuses even
        /// with this flag, until restored with `memhub fact unretire`.
        #[arg(long)]
        force: bool,
    },
    Reject {
        id: i64,
        #[arg(long)]
        reason: Option<String>,
        #[arg(long)]
        json: bool,
        #[arg(long)]
        actor: Option<String>,
    },
    Expire {
        #[arg(long, default_value_t = 30)]
        older_than_days: i64,
    },
    /// Read-only alias of `memhub prune scan`.
    Stale {
        #[arg(long)]
        json: bool,
    },
}

#[derive(Debug, Subcommand)]
pub enum PruneCommand {
    /// Print the standalone review workflow for an agent host.
    Policy {
        #[arg(long, value_enum)]
        host: crate::commands::prune::ApplyHost,
    },
    /// List cleanup candidates without acting on them.
    Scan {
        #[arg(long)]
        json: bool,
        /// Include guarded apply data for an interactive prune review.
        #[arg(long, visible_alias = "for-review", requires = "json")]
        for_wrap_up: bool,
        /// Reuse pair scores in a disposable local cache for interactive reviews.
        #[arg(long, requires = "for_wrap_up")]
        cache: bool,
    },
    /// Apply one reviewed action from a local JSON request file.
    Apply {
        /// 32 lowercase hex digits in .memhub/prune-apply-<request>.json.
        #[arg(long)]
        request: String,
        #[arg(long, value_enum)]
        host: crate::commands::prune::ApplyHost,
        /// Attribute this action to standalone /prune instead of /wrap-up.
        #[arg(long)]
        standalone: bool,
    },
    /// Hide this candidate until its source state changes.
    Dismiss {
        identifier: String,
        #[arg(long)]
        actor: Option<String>,
    },
    /// Delete one reviewed surplus backup batch on supported Windows storage.
    Backups {
        /// Confirm permanent deletion.
        #[arg(long)]
        yes: bool,
        /// Required on Windows: the exact identifier shown by `prune scan`.
        #[arg(long)]
        candidate: Option<String>,
    },
}

#[derive(Debug, Subcommand)]
pub enum FactCommand {
    Add {
        key: String,
        value: String,
        #[arg(long, default_value = "user")]
        source: String,
        /// Optional lightweight tag for the writing agent (issue #97).
        /// Purely additive and unenforced -- any non-empty string is
        /// accepted, no CHECK constraint. Suggested vocabulary: gotcha,
        /// env, preference, command, constraint.
        #[arg(long)]
        kind: Option<String>,
        /// Write to the machine-global store instead of this repo's
        /// DB. Requires `memhub global enable` in this repo (M9).
        #[arg(long)]
        global: bool,
        #[arg(long)]
        json: bool,
        #[arg(long)]
        actor: Option<String>,
    },
    /// Copy an existing repo fact into the machine-global store
    /// (copy, not move). Eligible repo hits still take precedence;
    /// unlike before, a retired fact won't be recalled locally.
    Promote {
        id: i64,
        /// Target the machine-global store. Required (the only
        /// promotion target in M9).
        #[arg(long)]
        global: bool,
        #[arg(long)]
        json: bool,
        #[arg(long)]
        actor: Option<String>,
    },
    /// List repo facts. Previously all were listed; now retired facts need --include-retired.
    List {
        /// Include retired facts with their retirement time and reason.
        #[arg(long)]
        include_retired: bool,
        #[arg(long)]
        json: bool,
    },
    /// Take a repo fact out of recall without deleting it (CLI only).
    Retire {
        #[arg(value_name = "ID-OR-KEY")]
        ident: String,
        #[arg(long)]
        reason: String,
        #[arg(long)]
        actor: Option<String>,
    },
    /// Restore a retired repo fact without re-verifying it (CLI only).
    Unretire {
        #[arg(value_name = "ID-OR-KEY")]
        ident: String,
        #[arg(long)]
        actor: Option<String>,
    },
    /// Refresh a fact's `verified_at` to now. Touches nothing else
    /// durable — no confidence reset, no source rewrite, no
    /// add-upsert dedupe path (unlike `fact add`). Accepts a numeric
    /// id or an exact key. CLI only — never exposed over MCP, since
    /// agent self-verification is exactly what the untrusted-writer
    /// guardrail forbids.
    Verify {
        ident: String,
        #[arg(long)]
        json: bool,
        #[arg(long)]
        actor: Option<String>,
    },
    /// Mark a fact superseded by another fact — demote-with-link, no-loss
    /// (Wave 3 L3). The old fact is not deleted; it is tagged with the
    /// replacement id. Before retirement it was still eligible for recall
    /// (with a penalty) and annotated in render. That still holds unless
    /// the old fact is separately retired. Both `<old>` and `--by <new>`
    /// accept a numeric id or an exact key. Durable + user-gated (CLI only); the MCP surface can only
    /// stage a `propose_supersede` for `memhub review accept`.
    Supersede {
        /// The fact being superseded (numeric id or exact key).
        old: String,
        /// The fact that replaces it (numeric id or exact key).
        #[arg(long = "by", value_name = "NEW")]
        by: String,
        #[arg(long)]
        json: bool,
        #[arg(long)]
        actor: Option<String>,
    },
}

#[derive(Debug, Subcommand)]
pub enum DocCommand {
    /// Ingest (or re-ingest) a markdown file; archived paths require `memhub doc unarchive`.
    ///
    /// Before archiving existed, unchanged content was a no-op and changed content
    /// replaced every chunk on any stored path. This still holds for unarchived
    /// paths; archived paths refuse until restored with `memhub doc unarchive`.
    Add {
        /// Path to the markdown file to ingest.
        file: PathBuf,
        /// Override the document title (defaults to the first heading or
        /// the file name).
        #[arg(long)]
        title: Option<String>,
        /// Ingest into the machine-global store (a broadly-applicable
        /// guide visible to every repo). Requires `memhub global
        /// enable` in this repo (M9).
        #[arg(long)]
        global: bool,
        #[arg(long)]
        json: bool,
        #[arg(long)]
        actor: Option<String>,
    },
    /// Preview repair of missing legacy document paths after a checkout move (repo only).
    RepairPaths {
        /// The previous absolute checkout root. Omit to use registered root or matching snapshot evidence.
        #[arg(long)]
        previous_root: Option<PathBuf>,
        /// Apply only the paths in a reviewed preview, using its confirmation token.
        #[arg(long, value_name = "TOKEN")]
        confirm: Option<String>,
        #[arg(long)]
        json: bool,
        #[arg(long)]
        actor: Option<String>,
    },
    /// List ingested documents.
    Ls {
        /// List documents in the machine-global store instead of this
        /// repo's. Requires `memhub global enable` in this repo (M9).
        #[arg(long)]
        global: bool,
        #[arg(long)]
        json: bool,
    },
    /// Take a repo document out of recall without deleting it (CLI only).
    Archive {
        #[arg(value_name = "ID-OR-PATH")]
        ident: String,
        #[arg(long)]
        reason: String,
        #[arg(long)]
        actor: Option<String>,
    },
    /// Restore an archived repo document to recall (CLI only).
    Unarchive {
        #[arg(value_name = "ID-OR-PATH")]
        ident: String,
        #[arg(long)]
        actor: Option<String>,
    },
    /// Remove a document (and its chunks) by id or path.
    Rm {
        ident: String,
        /// Remove from the machine-global store instead of this repo's.
        /// Requires `memhub global enable` in this repo (M9).
        #[arg(long)]
        global: bool,
        #[arg(long)]
        json: bool,
        #[arg(long)]
        actor: Option<String>,
    },
    /// Show a document's metadata and chunk breadcrumbs by id or path.
    Show {
        ident: String,
        /// Show from the machine-global store instead of this repo's.
        /// Requires `memhub global enable` in this repo (M9).
        #[arg(long)]
        global: bool,
        #[arg(long)]
        json: bool,
    },
}

#[derive(Debug, Subcommand)]
pub enum DecisionCommand {
    Add {
        title: String,
        #[arg(long)]
        rationale: String,
        /// Optional natural-language paraphrase. Prepended to the embed
        /// text and cross-encoder rerank input so jargon-titled
        /// decisions surface for plain-English queries (decision 72).
        #[arg(long)]
        summary: Option<String>,
        #[arg(long, default_value = "user")]
        source: String,
        /// Write to the machine-global store instead of this repo's
        /// DB. Requires `memhub global enable` in this repo (M9).
        #[arg(long)]
        global: bool,
        #[arg(long)]
        json: bool,
        #[arg(long)]
        actor: Option<String>,
    },
    /// Copy an existing repo decision into the machine-global store
    /// (copy, not move — the repo row stays and still wins locally).
    Promote {
        id: i64,
        /// Target the machine-global store. Required (the only
        /// promotion target in M9).
        #[arg(long)]
        global: bool,
        #[arg(long)]
        json: bool,
        #[arg(long)]
        actor: Option<String>,
    },
    /// Backfill (or overwrite) the natural-language summary on an
    /// existing decision. Empty string clears the summary back to NULL.
    /// Re-embeds the row inside the same transaction.
    SetSummary {
        id: i64,
        summary: String,
        #[arg(long)]
        json: bool,
        #[arg(long)]
        actor: Option<String>,
    },
    /// Retire a decision by supersession — demote-with-link, no-loss (Wave
    /// 3 L3, Q2: decisions retire by supersession, not age). The old
    /// decision's status flips to 'superseded' and links to the new one;
    /// it is NOT deleted (still rendered, still recallable but penalized)
    /// and drops out of the active-decisions list. Durable + user-gated
    /// (CLI only); MCP can only stage a `propose_supersede`.
    Supersede {
        /// The decision being retired (numeric id).
        old: i64,
        /// The decision that replaces it (numeric id).
        #[arg(long = "by", value_name = "NEW")]
        by: i64,
        #[arg(long)]
        json: bool,
        #[arg(long)]
        actor: Option<String>,
    },
    List {
        #[arg(long)]
        json: bool,
    },
}

#[derive(Debug, Clone, ValueEnum)]
pub enum TaskStatus {
    Open,
    Done,
    Blocked,
    Dropped,
    All,
}

impl TaskStatus {
    pub(crate) fn as_str(&self) -> &'static str {
        match self {
            Self::Open => "open",
            Self::Done => "done",
            Self::Blocked => "blocked",
            Self::Dropped => "dropped",
            Self::All => "all",
        }
    }
}

#[derive(Debug, Subcommand)]
pub enum TaskCommand {
    Add {
        title: String,
        #[arg(long)]
        notes: Option<String>,
        #[arg(long)]
        json: bool,
        #[arg(long)]
        actor: Option<String>,
    },
    List {
        #[arg(long, value_enum)]
        status: Option<TaskStatus>,
        /// Show at most this many tasks (most recently updated first).
        #[arg(long, value_parser = clap::value_parser!(u64).range(1..))]
        limit: Option<u64>,
        /// One line per task: id, status, title, first notes line (<=120 chars).
        #[arg(long, conflicts_with = "json")]
        brief: bool,
        #[arg(long)]
        json: bool,
    },
    Show {
        id: i64,
        #[arg(long)]
        json: bool,
    },
    /// Mark a task done. This still refreshes its update time and now also clears drop/keep undo data.
    Done {
        id: i64,
        #[arg(long)]
        json: bool,
        #[arg(long)]
        actor: Option<String>,
    },
    /// Drop an open or blocked task without deleting it (CLI only).
    Drop {
        id: i64,
        #[arg(long)]
        reason: String,
        #[arg(long)]
        actor: Option<String>,
    },
    /// Restore a dropped task to its previous status and update time (CLI only).
    Undrop {
        id: i64,
        #[arg(long)]
        actor: Option<String>,
    },
    /// Refresh an open or blocked task's last-updated time (CLI only).
    Keep {
        id: i64,
        #[arg(long)]
        actor: Option<String>,
    },
    /// Restore the update time saved by the latest task keep (CLI only).
    Unkeep {
        id: i64,
        #[arg(long)]
        actor: Option<String>,
    },
}

#[derive(Debug, Subcommand)]
pub enum CommandCommand {
    List {
        #[arg(long)]
        json: bool,
    },
    Verify {
        #[arg(value_enum)]
        kind: CommandKind,
        cmdline: String,
        #[arg(long)]
        exit_code: i64,
    },
}

#[derive(Debug, Clone, ValueEnum)]
pub enum CommandKind {
    Build,
    Test,
    Run,
    Lint,
    Other,
}

impl CommandKind {
    pub(crate) fn as_str(&self) -> &'static str {
        match self {
            Self::Build => "build",
            Self::Test => "test",
            Self::Run => "run",
            Self::Lint => "lint",
            Self::Other => "other",
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn floor(args: &[&str]) -> Option<f32> {
        let mut argv = vec!["memhub"];
        argv.extend_from_slice(args);
        match Cli::try_parse_from(argv)
            .expect("args should parse")
            .command
        {
            TopLevelCommand::Recall { rerank_cutoff, .. } => rerank_cutoff,
            TopLevelCommand::Eval {
                command: EvalCommand::Retrieval { rerank_cutoff, .. },
            } => rerank_cutoff,
            TopLevelCommand::Eval {
                command:
                    EvalCommand::Locate {
                        min_rerank_score, ..
                    },
            } => min_rerank_score,
            other => panic!("unexpected command: {other:?}"),
        }
    }

    #[test]
    fn cutoff_flags_accept_space_separated_negative_value() {
        for (cmd, flag) in [
            (&["recall", "x"][..], "--rerank-cutoff"),
            (&["recall", "x"][..], "--min-rerank-score"),
            (&["eval", "retrieval"][..], "--rerank-cutoff"),
            (&["eval", "retrieval"][..], "--min-rerank-score"),
            (&["eval", "locate"][..], "--min-rerank-score"),
        ] {
            let spaced = [cmd, &[flag, "-1000"]].concat();
            let equals_arg = format!("{flag}=-1000");
            let equals = [cmd, &[equals_arg.as_str()]].concat();
            assert_eq!(floor(&spaced), Some(-1000.0), "{cmd:?} {flag}");
            assert_eq!(floor(&spaced), floor(&equals), "{cmd:?} {flag}");
        }
    }
}
