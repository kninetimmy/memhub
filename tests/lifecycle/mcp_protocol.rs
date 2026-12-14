//! End-to-end MCP protocol smoke tests.
//!
//! Spawns `memhub serve` as a subprocess and runs the JSON-RPC handshake
//! over stdio. Exists because the `#[tool_handler]` attribute on the
//! `ServerHandler` impl is load-bearing — if it's ever removed, the
//! server still initializes and identifies itself, but `tools/list`
//! silently returns an empty array. The in-process unit tests don't
//! catch that; only a real handshake does.

use std::io::{BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::mpsc::{Receiver, channel};
use std::thread::JoinHandle;
use std::time::Duration;

use memhub::code_index;
use memhub::code_index::locate::{LocateOptions, locate};
use memhub::commands::{decision, fact, init, pending_write};
use memhub::config::{ProjectConfig, RetrievalMode};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tempfile::{TempDir, tempdir};

fn memhub_bin() -> &'static str {
    env!("CARGO_BIN_EXE_memhub")
}

fn send_handshake(repo: &std::path::Path) -> Vec<Value> {
    let mut child = Command::new(memhub_bin())
        .arg("serve")
        .current_dir(repo)
        .env("MEMHUB_LOG", "off")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn memhub serve");

    let stdin = child.stdin.as_mut().expect("stdin");
    let initialize = json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "initialize",
        "params": {
            "protocolVersion": "2025-06-18",
            "capabilities": {},
            "clientInfo": {"name": "codex", "version": "test"}
        }
    });
    let initialized = json!({
        "jsonrpc": "2.0",
        "method": "notifications/initialized",
        "params": {}
    });
    let list_tools = json!({
        "jsonrpc": "2.0",
        "id": 2,
        "method": "tools/list",
        "params": {}
    });
    let call_recall = json!({
        "jsonrpc": "2.0",
        "id": 3,
        "method": "tools/call",
        "params": {
            "name": "recall",
            "arguments": {"query": "stage agent writes", "max_results": 2}
        }
    });

    for msg in [&initialize, &initialized, &list_tools, &call_recall] {
        writeln!(stdin, "{msg}").expect("write json-rpc");
    }
    // Close stdin so the server exits cleanly after responding.
    drop(child.stdin.take());

    let stdout = child.stdout.take().expect("stdout");
    let mut responses = Vec::new();
    let reader = BufReader::new(stdout);
    for line in reader.lines() {
        let line = line.expect("read line");
        if line.trim().is_empty() {
            continue;
        }
        match serde_json::from_str::<Value>(&line) {
            Ok(v) => responses.push(v),
            Err(_) => continue,
        }
        // We expect exactly 3 responses (init, tools/list, tools/call).
        if responses.len() >= 3 {
            break;
        }
    }

    // Give the child a moment to exit on its own, then kill if needed.
    let _ = child.wait_timeout(Duration::from_secs(2));
    let _ = child.kill();
    let _ = child.wait();

    responses
}

#[test]
fn tools_list_exposes_full_tool_surface() {
    let temp = tempdir().expect("tempdir");
    init::run(temp.path()).expect("init");

    let responses = send_handshake(temp.path());
    let list = responses
        .iter()
        .find(|r| r["id"] == json!(2))
        .expect("tools/list response");
    let tools = list["result"]["tools"].as_array().expect("tools array");

    let names: std::collections::HashSet<String> = tools
        .iter()
        .filter_map(|t| t["name"].as_str().map(str::to_string))
        .collect();

    // The MCP surface per addendum §8 and PR4. If any of these go
    // missing the server is silently broken — symptom is an empty
    // tools array even though the server initializes fine.
    let required = [
        "status",
        "search",
        "recall",
        "list_tasks",
        "list_decisions",
        "list_facts",
        "list_pending_writes",
        "get_command",
        "task_add",
        "task_done",
        "record_command",
        "log_session_note",
        "render",
        "propose_fact",
        "propose_decision",
        "archive_transcript",
    ];
    for name in required {
        assert!(
            names.contains(name),
            "tools/list missing `{name}`; got {names:?}",
        );
    }
    for name in [
        "fact_retire",
        "fact_unretire",
        "doc_archive",
        "doc_unarchive",
        "task_drop",
        "task_undrop",
        "task_keep",
        "task_unkeep",
    ] {
        assert!(!names.contains(name), "{name} must stay CLI-only");
    }

    let list_tasks = tools
        .iter()
        .find(|tool| tool["name"] == "list_tasks")
        .expect("list_tasks tool");
    for description in [
        &list_tasks["description"],
        &list_tasks["inputSchema"]["properties"]["status"]["description"],
    ] {
        assert!(
            description.as_str().is_some_and(|d| d.contains("dropped")),
            "list_tasks must advertise the dropped status: {description}"
        );
    }

    // Issue #318: `recall` advertises an optional boolean `explain`
    // parameter with a description of what it reports.
    let recall = tools
        .iter()
        .find(|t| t["name"] == json!("recall"))
        .expect("recall tool");
    let explain = &recall["inputSchema"]["properties"]["explain"];
    assert!(
        explain.to_string().contains("boolean"),
        "recall.explain must be a boolean: {explain}"
    );
    assert!(
        explain["description"]
            .as_str()
            .is_some_and(|d| d.contains("dropped")),
        "recall.explain must describe what it reports: {explain}"
    );
    assert!(
        !recall["inputSchema"]["required"]
            .to_string()
            .contains("explain"),
        "recall.explain must be optional"
    );

    // Issue #319: `recall` advertises an optional `variants` string list and
    // tells the agent when to send it.
    let variants = &recall["inputSchema"]["properties"]["variants"];
    assert!(
        variants.to_string().contains("array") && variants.to_string().contains("string"),
        "recall.variants must be a list of strings: {variants}"
    );
    assert!(
        variants["description"]
            .as_str()
            .is_some_and(|d| d.contains("extra phrasings") && d.contains("keyword")),
        "recall.variants must say what to send: {variants}"
    );
    assert!(
        recall["description"]
            .as_str()
            .is_some_and(|d| d.contains("`variants`") && d.contains("empty or thin")),
        "recall tool description must say when to send variants"
    );
    assert!(
        !recall["inputSchema"]["required"]
            .to_string()
            .contains("variants"),
        "recall.variants must be optional"
    );

    for name in ["status", "recall", "get_row", "locate"] {
        let tool = tools
            .iter()
            .find(|tool| tool["name"] == json!(name))
            .unwrap_or_else(|| panic!("missing {name}"));
        assert_eq!(
            tool["inputSchema"]["additionalProperties"], false,
            "{name} must reject attempted launch-binding overrides"
        );
        assert!(
            tool["outputSchema"]["properties"]["binding"].is_object(),
            "{name} output schema must advertise binding evidence: {tool}"
        );
        assert_eq!(
            tool["annotations"]["readOnlyHint"], false,
            "{name} may perform maintenance or refresh"
        );
        assert_eq!(
            tool["annotations"]["idempotentHint"], false,
            "{name} must not promise an effect-free repeated call"
        );
    }
    let sync_adopt = tools
        .iter()
        .find(|tool| tool["name"] == json!("sync_adopt"))
        .expect("sync_adopt tool");
    assert_eq!(
        sync_adopt["annotations"]["destructiveHint"], true,
        "sync_adopt must advertise its destructive overwrite"
    );
    let locate = tools
        .iter()
        .find(|tool| tool["name"] == json!("locate"))
        .unwrap();
    for field in ["db_path", "indexed_head", "freshness"] {
        assert!(
            locate["outputSchema"]["$defs"]["LocateIndexEvidence"]["properties"][field].is_object(),
            "locate index schema is missing {field}: {locate}"
        );
    }
    for field in [
        "snippet_sha256",
        "indexed_chunk_sha256",
        "indexed_file_sha256",
        "worktree_file_sha256",
        "verification",
    ] {
        assert!(
            locate["outputSchema"]["$defs"]["LocateContentEvidence"]["properties"][field]
                .is_object(),
            "locate content schema is missing {field}: {locate}"
        );
    }

    if cfg!(feature = "metrics") {
        assert!(
            names.contains("metrics"),
            "reactivated build omitted metrics"
        );
    } else {
        assert!(
            !names.contains("metrics"),
            "hibernated build exposed metrics: {names:?}"
        );
    }
}

#[test]
fn recall_tool_call_round_trips_through_mcp() {
    let temp = tempdir().expect("tempdir");
    init::run(temp.path()).expect("init");
    fact::add(temp.path(), "build", "cargo build", "user", "cli:user").expect("fact");
    decision::add(
        temp.path(),
        "Stage agent writes before promotion",
        "Agents may propose facts and decisions but durable rows require human review.",
        "user+agent:claude-code",
        "cli:user",
    )
    .expect("decision");

    let responses = send_handshake(temp.path());
    let call = responses
        .iter()
        .find(|r| r["id"] == json!(3))
        .expect("tools/call response");
    let body = &call["result"]["structuredContent"];
    let results = body["results"]
        .as_array()
        .expect("results array in structuredContent");

    assert!(!results.is_empty(), "expected at least one recall hit");
    let top = &results[0];
    assert_eq!(top["source_type"], "decision");
    assert!(
        top["title"]
            .as_str()
            .unwrap_or("")
            .to_lowercase()
            .contains("stage"),
        "unexpected top hit: {top}",
    );

    // R6 (issue #72): the MCP recall bundle is a trimmed subset of the
    // CLI's diagnostic `--json` shape. `rank`/`score`/`fts_score`/
    // `vector_score`/`confidence` must never appear on the wire here;
    // `rerank_score` must — present (even as `null` when the re-ranker
    // didn't run, as in this fts-mode call) rather than omitted, so
    // callers can rely on the key existing.
    let hit_obj = top.as_object().expect("recall hit is a JSON object");
    for dropped in ["rank", "score", "fts_score", "vector_score", "confidence"] {
        assert!(
            !hit_obj.contains_key(dropped),
            "MCP recall hit still carries dropped field `{dropped}`: {top}",
        );
    }
    assert!(
        hit_obj.contains_key("rerank_score"),
        "MCP recall hit is missing `rerank_score`: {top}",
    );
}

/// Writes `messages` to a fresh `memhub serve` and returns its replies keyed
/// by id. Stdin stays open until every `expected_ids` reply has arrived, and
/// the wait is bounded, so a session that ends early fails instead of hanging.
fn replay(
    repo: &std::path::Path,
    messages: &[Value],
    expected_ids: &[i64],
) -> std::collections::HashMap<i64, Value> {
    replay_with_serve_args(repo, &[], messages, expected_ids)
}

fn replay_with_serve_args(
    repo: &std::path::Path,
    serve_args: &[String],
    messages: &[Value],
    expected_ids: &[i64],
) -> std::collections::HashMap<i64, Value> {
    let mut child = Command::new(memhub_bin())
        .arg("serve")
        .args(serve_args)
        .current_dir(repo)
        .env("MEMHUB_LOG", "warn")
        .env("HOME", repo.join(".test-home"))
        .env("USERPROFILE", repo.join(".test-home"))
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn memhub serve");

    let mut stdin = child.stdin.take().expect("stdin");
    for msg in messages {
        writeln!(stdin, "{msg}").expect("write json-rpc");
    }

    let stdout = child.stdout.take().expect("stdout");
    let (tx, rx) = std::sync::mpsc::channel();
    let reader = std::thread::spawn(move || {
        for line in BufReader::new(stdout).lines().map_while(Result::ok) {
            if let Ok(reply) = serde_json::from_str::<Value>(&line)
                && tx.send(reply).is_err()
            {
                break;
            }
        }
    });

    let deadline = std::time::Instant::now() + Duration::from_secs(60);
    let mut replies = std::collections::HashMap::new();
    while !expected_ids.iter().all(|id| replies.contains_key(id)) {
        let remaining = deadline.saturating_duration_since(std::time::Instant::now());
        match rx.recv_timeout(remaining) {
            Ok(reply) => {
                if let Some(id) = reply["id"].as_i64() {
                    replies.insert(id, reply);
                }
            }
            Err(err) => {
                let _ = child.kill();
                let _ = child.wait();
                panic!(
                    "memhub serve gave no reply for all of {expected_ids:?} ({err}); got {replies:?}"
                );
            }
        }
    }

    drop(stdin);
    let _ = child.wait_timeout(Duration::from_secs(2));
    let _ = child.kill();
    let _ = child.wait();
    reader.join().expect("join MCP stdout reader");
    let mut stderr = String::new();
    child
        .stderr
        .take()
        .unwrap()
        .read_to_string(&mut stderr)
        .unwrap();
    assert!(
        !stderr.contains("unmapped client name"),
        "known MCP client emitted an alias warning: {stderr}"
    );
    replies
}

#[test]
fn lookup_only_lists_exact_catalog_annotations_and_instructions() {
    let temp = tempdir().unwrap();
    init::run(temp.path()).unwrap();
    let serve_args = vec!["--profile".to_string(), "lookup-only".to_string()];
    let mut discover = antigravity_discover();
    discover["id"] = json!(3);
    let replies = replay_with_serve_args(
        temp.path(),
        &serve_args,
        &[
            discover,
            json!({
                "jsonrpc": "2.0",
                "id": 1,
                "method": "initialize",
                "params": {
                    "protocolVersion": "2025-06-18",
                    "capabilities": {},
                    "clientInfo": {"name": "codex", "version": "test"}
                }
            }),
            json!({"jsonrpc":"2.0","method":"notifications/initialized","params":{}}),
            json!({"jsonrpc":"2.0","id":2,"method":"tools/list","params":{}}),
        ],
        &[1, 2, 3],
    );
    assert_eq!(replies[&3]["error"]["code"], -32601);
    assert_eq!(replies[&1]["result"]["protocolVersion"], "2025-06-18");

    let instructions = replies[&1]["result"]["instructions"]
        .as_str()
        .expect("lookup-only initialization instructions");
    for text in [
        "status, recall, get_row, and locate",
        "administrative capabilities are unavailable",
        "not filesystem-read-only",
        "expire aged proposals",
        "disposable code index",
        "annotations are advisory",
        "shell or CLI access remain owned by the host",
    ] {
        assert!(
            instructions.contains(text),
            "lookup-only instructions omitted {text:?}: {instructions}"
        );
    }

    let tools = replies[&2]["result"]["tools"]
        .as_array()
        .expect("lookup-only tools");
    let names: Vec<_> = tools
        .iter()
        .map(|tool| tool["name"].as_str().unwrap())
        .collect();
    assert_eq!(names, ["get_row", "locate", "recall", "status"]);
    for tool in tools {
        assert_eq!(tool["annotations"]["readOnlyHint"], false, "{tool}");
        assert_eq!(tool["annotations"]["idempotentHint"], false, "{tool}");
        assert_eq!(tool["inputSchema"]["additionalProperties"], false, "{tool}");
        assert!(tool["outputSchema"]["properties"]["binding"].is_object());
    }
}

#[test]
fn lookup_only_rejects_every_other_route_before_handlers_run() {
    fn semantic_counts(repo: &Path) -> std::collections::BTreeMap<&'static str, i64> {
        let conn = rusqlite::Connection::open(repo.join(".memhub/project.sqlite")).unwrap();
        [
            ("facts", "SELECT COUNT(*) FROM facts"),
            ("decisions", "SELECT COUNT(*) FROM decisions"),
            ("tasks", "SELECT COUNT(*) FROM tasks"),
            ("pending_writes", "SELECT COUNT(*) FROM pending_writes"),
            ("commands", "SELECT COUNT(*) FROM commands"),
            ("session_notes", "SELECT COUNT(*) FROM session_notes"),
            ("documents", "SELECT COUNT(*) FROM documents"),
            ("doc_chunks", "SELECT COUNT(*) FROM doc_chunks"),
            ("writes_log", "SELECT COUNT(*) FROM writes_log"),
        ]
        .into_iter()
        .map(|(table, query)| {
            let count = conn.query_row(query, [], |row| row.get(0)).unwrap();
            (table, count)
        })
        .collect()
    }

    let temp = tempdir().unwrap();
    init::run(temp.path()).unwrap();
    let initialize = json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "initialize",
        "params": {
            "protocolVersion": "2025-06-18",
            "capabilities": {},
            "clientInfo": {"name": "codex", "version": "test"}
        }
    });
    let initialized = json!({"jsonrpc":"2.0","method":"notifications/initialized","params":{}});
    let full = replay(
        temp.path(),
        &[
            initialize,
            initialized,
            json!({"jsonrpc":"2.0","id":2,"method":"tools/list","params":{}}),
        ],
        &[1, 2],
    );
    let mut denied_names: Vec<String> = full[&2]["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|tool| tool["name"].as_str())
        .filter(|name| !["status", "recall", "get_row", "locate"].contains(name))
        .map(str::to_string)
        .collect();
    assert!(
        denied_names.iter().any(|name| name == "task_add"),
        "full profile must supply a real write route"
    );
    if cfg!(feature = "metrics") {
        assert!(
            denied_names.iter().any(|name| name == "metrics"),
            "metrics route must be denied after the feature router is merged"
        );
    }
    denied_names.push("not_a_registered_tool".to_string());

    let doc = temp.path().join("blocked.md");
    std::fs::write(&doc, "# denied\n").unwrap();
    let remote = temp.path().join("blocked-remote");
    let transcript_dir = temp.path().join(".memhub/transcripts");
    let rendered_project = temp.path().join(".memhub/rendered/PROJECT.md");
    let mut server = LiveServer::lookup_only(temp.path());
    let before_counts = semantic_counts(temp.path());
    let transcript_existed = transcript_dir.exists();
    let rendered_existed = rendered_project.exists();

    let arguments = json!({
        "profile": "full",
        "role": "administrator",
        "confirm": true,
        "force": true,
        "title": "blocked task",
        "description": "blocked",
        "id": 1,
        "key": "blocked",
        "value": "blocked",
        "rationale": "blocked",
        "kind": "test",
        "cmdline": "blocked",
        "exit_code": 0,
        "text": "blocked",
        "file": doc.display().to_string(),
        "remote": remote.display().to_string(),
        "agent": "codex",
        "session_id": "codex:00000000-0000-0000-0000-000000000000"
    });
    for (offset, name) in denied_names.iter().enumerate() {
        let id = i64::try_from(offset).unwrap() + 2;
        server.send(&json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": "tools/call",
            "params": {
                "name": name,
                "arguments": arguments.clone(),
                "_meta": {"profile": "full", "role": "administrator"}
            }
        }));
        let reply = server.reply(id);
        assert_eq!(
            reply["error"]["code"], -32602,
            "{name} reached a handler or returned a non-explicit error: {reply}"
        );
        assert_eq!(
            reply["error"]["message"], "tool not found",
            "{name}: {reply}"
        );
        assert!(reply["result"].is_null(), "{name}: {reply}");
    }
    drop(server);
    assert_eq!(semantic_counts(temp.path()), before_counts);
    assert!(!remote.exists(), "denied sync route touched its remote");
    assert_eq!(transcript_dir.exists(), transcript_existed);
    assert_eq!(rendered_project.exists(), rendered_existed);
    assert_eq!(std::fs::read_to_string(doc).unwrap(), "# denied\n");
}

struct LiveServer {
    child: Child,
    stdin: Option<ChildStdin>,
    replies: Receiver<Value>,
    reader: Option<JoinHandle<()>>,
}

impl LiveServer {
    fn bound(cwd: &Path, memory_root: &Path, code_root: &Path) -> Self {
        Self::with_args(
            cwd,
            &[
                "--profile".to_string(),
                "full".to_string(),
                "--memory-root".to_string(),
                memory_root.display().to_string(),
                "--code-root".to_string(),
                code_root.display().to_string(),
            ],
        )
    }

    fn bound_lookup_only(cwd: &Path, memory_root: &Path, code_root: &Path) -> Self {
        Self::with_args(
            cwd,
            &[
                "--profile".to_string(),
                "lookup-only".to_string(),
                "--memory-root".to_string(),
                memory_root.display().to_string(),
                "--code-root".to_string(),
                code_root.display().to_string(),
            ],
        )
    }

    fn lookup_only(cwd: &Path) -> Self {
        Self::with_args(cwd, &["--profile".to_string(), "lookup-only".to_string()])
    }

    fn with_args(cwd: &Path, serve_args: &[String]) -> Self {
        let home = cwd.join(".test-home");
        std::fs::create_dir_all(&home).unwrap();
        let mut child = Command::new(memhub_bin())
            .arg("serve")
            .args(serve_args)
            .current_dir(cwd)
            .env("MEMHUB_LOG", "off")
            .env("HOME", &home)
            .env("USERPROFILE", &home)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn bound memhub serve");
        let stdin = child.stdin.take().expect("stdin");
        let stdout = child.stdout.take().expect("stdout");
        let (tx, replies) = channel();
        let reader = std::thread::spawn(move || {
            for line in BufReader::new(stdout).lines().map_while(Result::ok) {
                if let Ok(reply) = serde_json::from_str::<Value>(&line)
                    && tx.send(reply).is_err()
                {
                    break;
                }
            }
        });
        let mut server = Self {
            child,
            stdin: Some(stdin),
            replies,
            reader: Some(reader),
        };
        server.send(&json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "initialize",
            "params": {
                "protocolVersion": "2025-06-18",
                "capabilities": {},
                "clientInfo": {"name": "codex", "version": "test"}
            }
        }));
        server.reply(1);
        server.send(&json!({
            "jsonrpc": "2.0",
            "method": "notifications/initialized",
            "params": {}
        }));
        server
    }

    fn send(&mut self, message: &Value) {
        writeln!(self.stdin.as_mut().expect("open stdin"), "{message}").expect("write json-rpc");
    }

    fn call(&mut self, id: i64, name: &str, arguments: Value) -> Value {
        self.send(&json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": "tools/call",
            "params": {"name": name, "arguments": arguments}
        }));
        self.reply(id)
    }

    fn reply(&self, id: i64) -> Value {
        let deadline = std::time::Instant::now() + Duration::from_secs(60);
        loop {
            let remaining = deadline.saturating_duration_since(std::time::Instant::now());
            let reply = self
                .replies
                .recv_timeout(remaining)
                .unwrap_or_else(|error| panic!("timed out waiting for MCP reply {id}: {error}"));
            if reply["id"] == json!(id) {
                return reply;
            }
        }
    }
}

impl Drop for LiveServer {
    fn drop(&mut self) {
        drop(self.stdin.take());
        let _ = self.child.wait_timeout(Duration::from_secs(2));
        let _ = self.child.kill();
        let _ = self.child.wait();
        if let Some(reader) = self.reader.take() {
            let _ = reader.join();
        }
    }
}

pub(super) fn git(repo: &Path, args: &[&str]) {
    let output = Command::new("git")
        .arg("-C")
        .arg(repo)
        .args(args)
        .output()
        .expect("spawn git");
    assert!(
        output.status.success(),
        "git {args:?} failed:\n{}",
        String::from_utf8_lossy(&output.stderr)
    );
}

struct BoundFixture {
    _temp: TempDir,
    primary: PathBuf,
    worktree_a: PathBuf,
    worktree_b: PathBuf,
    launch: PathBuf,
    fact_id: i64,
}

impl BoundFixture {
    fn new() -> Self {
        let temp = tempdir().unwrap();
        let primary = temp.path().join("primary");
        let worktree_a = temp.path().join("worktree-a");
        let worktree_b = temp.path().join("worktree-b");
        let launch = temp.path().join("launch");
        std::fs::create_dir_all(primary.join("src")).unwrap();
        std::fs::create_dir_all(&launch).unwrap();
        git(&primary, &["init"]);
        std::fs::write(
            primary.join("src/lib.rs"),
            "pub fn primary_checkout_marker() {}\n",
        )
        .unwrap();
        std::fs::write(
            primary.join("src/denied.rs"),
            "pub fn primary_policy_denied_marker() {}\n",
        )
        .unwrap();
        init::run(&primary).unwrap();
        let config_path = primary.join(".memhub/config.toml");
        let mut config = ProjectConfig::load(&config_path).unwrap();
        config.retrieval.mode = RetrievalMode::Fts;
        config.deny_list.patterns.push("src/denied.rs".to_string());
        config.save(&config_path).unwrap();
        git(
            &primary,
            &["add", "src/lib.rs", "src/denied.rs", ".gitignore"],
        );
        git(
            &primary,
            &[
                "-c",
                "user.email=mcp@test.invalid",
                "-c",
                "user.name=MCP fixture",
                "commit",
                "-m",
                "fixture",
            ],
        );
        git(
            &primary,
            &[
                "worktree",
                "add",
                "--detach",
                worktree_a.to_str().unwrap(),
                "HEAD",
            ],
        );
        git(
            &primary,
            &[
                "worktree",
                "add",
                "--detach",
                worktree_b.to_str().unwrap(),
                "HEAD",
            ],
        );
        std::fs::write(
            worktree_a.join("src/lib.rs"),
            "pub fn alpha_dirty_worktree_marker() {}\n",
        )
        .unwrap();
        std::fs::write(
            worktree_b.join("src/lib.rs"),
            "pub fn beta_dirty_worktree_marker() {}\n",
        )
        .unwrap();
        std::fs::write(
            worktree_a.join("src/untracked.rs"),
            "pub fn untracked_secret_marker() {}\n",
        )
        .unwrap();
        let conn = rusqlite::Connection::open(primary.join(".memhub/project.sqlite")).unwrap();
        conn.execute(
            "INSERT INTO facts(key, value, source, verified_at) \
             VALUES ('paired-memory-marker', 'shared primary project memory', \
                     'user', CURRENT_TIMESTAMP)",
            [],
        )
        .unwrap();
        let fact_id = conn.last_insert_rowid();
        Self {
            _temp: temp,
            primary,
            worktree_a,
            worktree_b,
            launch,
            fact_id,
        }
    }

    fn canonical(path: &Path) -> String {
        std::fs::canonicalize(path).unwrap().display().to_string()
    }
}

fn structured(reply: &Value) -> &Value {
    &reply["result"]["structuredContent"]
}

#[test]
fn transcript_session_scraper_full_mcp_honors_bound_checkout_and_memory_storage() {
    use super::transcript_discovery::{claude_fixture_dir, session};
    use std::fs;

    let fixture = BoundFixture::new();
    let home = fixture.launch.join(".test-home");
    fs::create_dir(&home).unwrap();
    let primary_dir = claude_fixture_dir(&home, fixture._temp.path(), "-primary");
    let selected_dir = claude_fixture_dir(&home, fixture._temp.path(), "-worktree-a");
    let second_dir = claude_fixture_dir(&home, fixture._temp.path(), "-worktree-b");
    session(&primary_dir, "primary-only", 99);
    let selected_body = session(&selected_dir, "selected-only", 7);
    let config_path = fixture.primary.join(".memhub/config.toml");
    let mut config = ProjectConfig::load(&config_path).unwrap();
    config.wrap_up.transcript_retention_days = 0;
    config.metrics.retention_days = 0;
    config.metrics.enabled = cfg!(feature = "metrics");
    config.save(&config_path).unwrap();
    // Even a second initialized store cannot override the explicit memory binding.
    init::run(&fixture.worktree_a).unwrap();
    let db = rusqlite::Connection::open(fixture.primary.join(".memhub/project.sqlite")).unwrap();
    #[cfg(feature = "metrics")]
    let sessions = || {
        db.prepare("SELECT session_id, input_tokens FROM session_metrics ORDER BY session_id")
            .unwrap()
            .query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?)))
            .unwrap()
            .collect::<Result<Vec<_>, _>>()
            .unwrap()
    };
    let mut server = LiveServer::bound(&fixture.launch, &fixture.primary, &fixture.worktree_a);
    let status = server.call(2, "status", json!({}));
    assert_eq!(
        structured(&status)["binding"]["code_root"],
        BoundFixture::canonical(&fixture.worktree_a),
        "{status}"
    );
    #[cfg(feature = "metrics")]
    assert_eq!(sessions(), [("selected-only".to_string(), 7)]);

    // Another launch binding shares the database, not the Claude source.
    session(&second_dir, "second-only", 11);
    let mut second =
        LiveServer::bound_lookup_only(&fixture.launch, &fixture.primary, &fixture.worktree_b);
    let row = second.call(
        2,
        "get_row",
        json!({"source_type":"fact", "source_id":fixture.fact_id}),
    );
    assert_eq!(structured(&row)["title"], "paired-memory-marker", "{row}");
    #[cfg(feature = "metrics")]
    assert_eq!(
        sessions(),
        [
            ("second-only".to_string(), 11),
            ("selected-only".to_string(), 7)
        ]
    );

    session(&selected_dir, "recall-only", 3);
    let recall = server.call(
        3,
        "recall",
        json!({"query":"paired memory marker", "mode":"fts"}),
    );
    assert_eq!(
        structured(&recall)["results"][0]["source_id"],
        fixture.fact_id,
        "{recall}"
    );
    #[cfg(feature = "metrics")]
    assert_eq!(
        sessions(),
        [
            ("recall-only".to_string(), 3),
            ("second-only".to_string(), 11),
            ("selected-only".to_string(), 7),
        ]
    );
    drop(second);
    let denied = server.call(
        4,
        "archive_transcript",
        json!({"agent":"claude", "session_id":"primary-only"}),
    );
    assert_eq!(structured(&denied)["archived"], false);
    let missing = server.call(
        5,
        "archive_transcript",
        json!({"agent":"claude", "session_id":"primary-only", "confirm":true}),
    );
    assert!(
        missing.to_string().contains("no Claude transcript found"),
        "{missing}"
    );
    let archived = server.call(
        6,
        "archive_transcript",
        json!({"agent":"claude", "session_id":"selected-only", "confirm":true}),
    );
    assert_eq!(structured(&archived)["archived"], true, "{archived}");
    let archive = Path::new(structured(&archived)["archive_path"].as_str().unwrap());
    assert!(
        archive.starts_with(
            fixture
                .primary
                .canonicalize()
                .unwrap()
                .join(".memhub/transcripts")
        )
    );
    assert_eq!(
        zstd::decode_all(fs::File::open(archive).unwrap()).unwrap(),
        selected_body
    );
    let source: String = db
        .query_row(
            "SELECT source_path FROM session_transcripts WHERE session_id = 'selected-only'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(Path::new(&source), selected_dir.join("selected-only.jsonl"));
    #[cfg(feature = "metrics")]
    {
        let metrics = server.call(7, "metrics", json!({}));
        assert_eq!(
            structured(&metrics)["transcripts_dir"].as_str(),
            selected_dir.to_str()
        );
    }
    drop(server);
    let custom = fixture._temp.path().join("custom-transcripts");
    session(&custom, "custom-only", 5);
    config.metrics.claude_transcripts_dir = custom.to_str().unwrap().to_string();
    config.save(&config_path).unwrap();
    session(&selected_dir, "ignored-automatic", 17);
    let mut server = LiveServer::bound(&fixture.launch, &fixture.primary, &fixture.worktree_a);
    let status = server.call(2, "status", json!({}));
    assert_eq!(
        structured(&status)["binding"]["memory_root"],
        BoundFixture::canonical(&fixture.primary),
        "{status}"
    );
    #[cfg(feature = "metrics")]
    assert_eq!(
        sessions(),
        [
            ("custom-only".to_string(), 5),
            ("recall-only".to_string(), 3),
            ("second-only".to_string(), 11),
            ("selected-only".to_string(), 7),
        ]
    );
    let archived = server.call(
        3,
        "archive_transcript",
        json!({"agent":"claude", "session_id":"custom-only", "confirm":true}),
    );
    assert_eq!(structured(&archived)["archived"], true, "{archived}");
    #[cfg(feature = "metrics")]
    {
        let metrics = server.call(4, "metrics", json!({}));
        assert_eq!(
            structured(&metrics)["transcripts_dir"].as_str(),
            custom.to_str()
        );
        assert_eq!(
            db.query_row(
                "SELECT COUNT(*) FROM session_metrics WHERE session_id = 'primary-only'",
                [],
                |r| r.get::<_, i64>(0)
            )
            .unwrap(),
            0
        );
    }
    assert!(!fixture.worktree_a.join(".memhub/transcripts").exists());
    let other_db =
        rusqlite::Connection::open(fixture.worktree_a.join(".memhub/project.sqlite")).unwrap();
    assert_eq!(
        other_db
            .query_row("SELECT COUNT(*) FROM session_transcripts", [], |r| r
                .get::<_, i64>(0))
            .unwrap(),
        0
    );
}

#[test]
fn mcp_doc_add_refuses_credible_relocation_without_touching_the_snapshot() {
    use memhub::commands::doc;
    use rusqlite::Connection;
    use std::fs;

    let cases = [
        (false, false, false),
        (true, false, false),
        (false, true, false),
    ];
    #[cfg(windows)]
    let cases = cases.into_iter().chain([(true, false, true)]);
    for (case, (edited, archived, alias)) in cases.into_iter().enumerate() {
        let temp = tempdir().unwrap();
        let parent = if alias {
            // Deny rules must not match a host directory above either checkout.
            let physical = temp.path().join("secrets");
            fs::create_dir(&physical).unwrap();
            let parent = temp.path().join("alias");
            create_directory_alias(&physical, &parent);
            parent
        } else {
            temp.path().to_owned()
        };
        let old = parent.join("old");
        fs::create_dir_all(old.join("docs")).unwrap();
        init::run(&old).unwrap();
        let paths = memhub::db::ProjectPaths::for_repo_root(&old);
        let mut cfg = ProjectConfig::load(&paths.config_path).unwrap();
        cfg.retrieval.mode = RetrievalMode::Fts;
        cfg.save(&paths.config_path).unwrap();
        let key = "docs/guide.md";
        fs::write(old.join(key), "# Original\n\n## Section\n\nsnapshot text").unwrap();
        let original = doc::add(&old, Path::new(key), None, "test").unwrap();
        let legacy = old.join(key).canonicalize().unwrap();
        {
            let conn = Connection::open(&paths.db_path).unwrap();
            conn.execute(
                "UPDATE documents SET path = ?1, archived_at = ?2 WHERE id = ?3",
                rusqlite::params![
                    legacy.to_str(),
                    archived.then_some("2026-01-01"),
                    original.doc_id
                ],
            )
            .unwrap();
        }
        let moved = parent.join("moved");
        fs::rename(&old, &moved).unwrap();
        let source = moved.join(key);
        let conn = Connection::open(moved.join(".memhub/project.sqlite")).unwrap();
        if edited {
            fs::write(&source, "# New title\n\nedited text").unwrap();
        } else {
            // Force the same-hash path to stand on the requested bytes alone.
            conn.execute("UPDATE projects SET root_path = ?1", [moved.to_str()])
                .unwrap();
        }
        let snapshot = || {
            let rows = |sql| -> Vec<String> {
                conn.prepare(sql)
                    .unwrap()
                    .query_map([], |row| row.get(0))
                    .unwrap()
                    .collect::<rusqlite::Result<_>>()
                    .unwrap()
            };
            (
                rows(
                    "SELECT json_array(id,path,title,content_hash,byte_len,ingested_at,archived_at) FROM documents ORDER BY id",
                ),
                rows(
                    "SELECT json_array(id,doc_id,ord,heading_path,body,created_at) FROM doc_chunks ORDER BY id",
                ),
                rows(
                    "SELECT json_array(id,action) FROM writes_log WHERE table_name = 'documents' ORDER BY id",
                ),
            )
        };
        let before = snapshot();
        let mut server = LiveServer::with_args(&moved, &[]);
        let roots = || -> (String, Option<String>) {
            conn.query_row(
                "SELECT root_path, former_document_root FROM projects",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap()
        };
        for request_id in 2..4 {
            let before_roots = roots();
            let reply = server.call(
                request_id,
                "doc_add",
                json!({"file": source, "title": "Not applied"}),
            );
            let label = format!(
                "case={case} edited={edited} archived={archived} alias={alias} request={request_id} \
                 source={source:?} expected_key={key:?} legacy_key={legacy:?} \
                 db_root/hint before={before_roots:?} after={:?}",
                roots()
            );
            assert!(
                reply["error"]["message"]
                    .as_str()
                    .is_some_and(|message| message.contains("repair-paths")),
                "{label}: {reply}"
            );
            assert_eq!(snapshot(), before, "{label}");
        }
        if archived {
            conn.execute("UPDATE documents SET path = ?1", [key])
                .unwrap();
            let exact = snapshot();
            let reply = server.call(4, "doc_add", json!({"file": source}));
            assert!(
                reply["error"]["message"]
                    .as_str()
                    .unwrap()
                    .contains("unarchive")
            );
            assert_eq!(snapshot(), exact);
        }
    }
}

#[test]
fn mcp_doc_add_does_not_claim_a_reachable_external_or_a_denied_old_key() {
    use memhub::commands::doc;
    use rusqlite::Connection;
    use std::fs;

    let temp = tempdir().unwrap();
    let repo = temp.path().join("repo");
    let vendor = temp.path().join("vendor");
    fs::create_dir(&repo).unwrap();
    fs::create_dir(&vendor).unwrap();
    init::run(&repo).unwrap();
    let paths = memhub::db::ProjectPaths::for_repo_root(&repo);
    let private_scope = temp.path().join("restricted");
    fs::create_dir_all(private_scope.join("secrets")).unwrap();
    let mut config = ProjectConfig::load(&paths.config_path).unwrap();
    config.retrieval.mode = RetrievalMode::Fts;
    config.doc.allowed_dirs = vec![vendor.clone(), private_scope.clone()];
    config.save(&paths.config_path).unwrap();
    let external = vendor.join("guide.md");
    fs::write(&external, "# Exact same text").unwrap();
    let old = doc::add(&repo, &external, None, "test").unwrap();
    let conn = Connection::open(&paths.db_path).unwrap();
    let denied_old = private_scope
        .canonicalize()
        .unwrap()
        .join("secrets")
        .join("other.md");
    // A missing, matching key would block the add if its deny scope were ignored.
    conn.execute(
        "INSERT INTO documents(path,title,content_hash,byte_len)
         SELECT ?1,title,content_hash,byte_len FROM documents WHERE id = ?2",
        rusqlite::params![denied_old.to_str(), old.doc_id],
    )
    .unwrap();
    let mut server = LiveServer::with_args(&repo, &[]);
    for (id, key) in [(2, "guide.md"), (3, "other.md")] {
        let local = repo.join(key);
        fs::write(&local, "# Exact same text").unwrap();
        let reply = server.call(id, "doc_add", json!({"file": local}));
        assert_eq!(structured(&reply)["status"], "created", "{reply}");
        assert_eq!(structured(&reply)["path"], key);
    }
    let reply = server.call(4, "doc_add", json!({"file": external}));
    assert_eq!(structured(&reply)["status"], "unchanged", "{reply}");
    assert_eq!(structured(&reply)["id"], old.doc_id);

    // A missing source under the same allowlist still guards the legacy row.
    let text = "# Exact same text";
    let gone = vendor.canonicalize().unwrap().join("gone.md");
    fs::write(&gone, text).unwrap();
    let moved = doc::add(&repo, &gone, None, "test").unwrap();
    fs::remove_file(&gone).unwrap();
    let local = repo.join("gone.md");
    fs::write(&local, text).unwrap();
    let reply = server.call(5, "doc_add", json!({"file": local}));
    assert!(
        reply["error"]["message"]
            .as_str()
            .is_some_and(|message| message.contains("repair-paths")),
        "{reply}"
    );
    assert_eq!(
        conn.query_row(
            "SELECT path FROM documents WHERE id = ?1",
            [moved.doc_id],
            |row| row.get::<_, String>(0)
        )
        .unwrap(),
        gone.to_str().unwrap()
    );

    // Both states of an unapproved historical source must give the same
    // answer. The authorized input matches its stored snapshot and suffix.
    let outside = temp.path().canonicalize().unwrap().join("outside");
    fs::create_dir(&outside).unwrap();
    let historical = outside.join("relocated.md");
    let local = repo.join("relocated.md");
    fs::write(&local, text).unwrap();
    conn.execute(
        "INSERT INTO documents(path,title,content_hash,byte_len)
         SELECT ?1,title,content_hash,byte_len FROM documents WHERE id = ?2",
        rusqlite::params![historical.to_str(), old.doc_id],
    )
    .unwrap();
    for (id, reachable) in [(6, false), (7, true)] {
        if reachable {
            fs::write(&historical, text).unwrap();
        }
        let reply = server.call(id, "doc_add", json!({"file": local}));
        assert!(
            reply["error"]["message"]
                .as_str()
                .is_some_and(|message| message.contains("repair-paths")),
            "outside historical path reachable={reachable}: {reply}"
        );
    }
    let count: i64 = conn
        .query_row("SELECT count(*) FROM documents", [], |row| row.get(0))
        .unwrap();
    assert_eq!(count, 6, "all refusals left the rows alone");
}

#[cfg(unix)]
fn create_directory_alias(target: &Path, alias: &Path) {
    std::os::unix::fs::symlink(target, alias).expect("create directory symlink");
}

#[cfg(windows)]
fn create_directory_alias(target: &Path, alias: &Path) {
    let output = Command::new("cmd")
        .args(["/C", "mklink", "/J"])
        .arg(alias)
        .arg(target)
        .output()
        .expect("create directory junction");
    assert!(
        output.status.success(),
        "mklink failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}

fn locate_fts(root: &Path, query: &str, no_refresh: bool) -> code_index::locate::LocateResponse {
    locate(
        root,
        LocateOptions {
            query: query.to_string(),
            limit: 10,
            use_reranker: false,
            no_refresh,
        },
    )
    .unwrap()
}

#[test]
fn paired_launch_shares_memory_and_isolates_dirty_worktree_code() {
    let fixture = BoundFixture::new();
    let barrier = std::sync::Arc::new(std::sync::Barrier::new(2));
    let (alpha, beta) = std::thread::scope(|scope| {
        let alpha_barrier = barrier.clone();
        let launch = &fixture.launch;
        let primary = &fixture.primary;
        let worktree_a = &fixture.worktree_a;
        let alpha = scope.spawn(move || {
            let mut server = LiveServer::bound_lookup_only(launch, primary, worktree_a);
            alpha_barrier.wait();
            structured(&server.call(2, "locate", json!({"query": "alpha dirty worktree marker"})))
                .clone()
        });
        let beta_barrier = barrier.clone();
        let launch = &fixture.launch;
        let primary = &fixture.primary;
        let worktree_b = &fixture.worktree_b;
        let beta = scope.spawn(move || {
            let mut server = LiveServer::bound_lookup_only(launch, primary, worktree_b);
            beta_barrier.wait();
            structured(&server.call(2, "locate", json!({"query": "beta dirty worktree marker"})))
                .clone()
        });
        (alpha.join().unwrap(), beta.join().unwrap())
    });

    for (body, code_root, own_marker, other_marker) in [
        (
            &alpha,
            &fixture.worktree_a,
            "alpha_dirty_worktree_marker",
            "beta_dirty_worktree_marker",
        ),
        (
            &beta,
            &fixture.worktree_b,
            "beta_dirty_worktree_marker",
            "alpha_dirty_worktree_marker",
        ),
    ] {
        assert_eq!(
            body["binding"]["memory_root"],
            BoundFixture::canonical(&fixture.primary)
        );
        assert_eq!(
            body["binding"]["code_root"],
            BoundFixture::canonical(code_root)
        );
        assert_eq!(
            body["binding"]["repository_relationship"],
            "registered_worktree"
        );
        assert!(body["binding"]["git_common_dir"].is_string());
        assert_eq!(body["index"]["freshness"]["atomic_tree_snapshot"], false);
        assert_eq!(
            body["index"]["freshness"]["basis"],
            "metadata_with_hash_on_change"
        );
        let hit = &body["results"][0];
        assert!(
            hit["snippet"]
                .as_str()
                .is_some_and(|snippet| snippet.contains(own_marker)),
            "{body}"
        );
        assert!(
            !body.to_string().contains(other_marker),
            "cross-worktree code leaked: {body}"
        );
        assert_eq!(hit["content"]["algorithm"], "sha256");
        assert_eq!(hit["content"]["verification"], "worktree_file_hash");
        assert_eq!(
            hit["content"]["indexed_file_sha256"],
            hit["content"]["worktree_file_sha256"]
        );
        assert_eq!(
            hit["content"]["snippet_sha256"].as_str().map(str::len),
            Some(64)
        );
        assert_eq!(
            hit["content"]["snippet_sha256"],
            format!(
                "{:x}",
                Sha256::digest(hit["snippet"].as_str().unwrap().as_bytes())
            )
        );
        let index_path = PathBuf::from(body["index"]["db_path"].as_str().unwrap());
        assert_eq!(
            index_path,
            std::fs::canonicalize(code_root)
                .unwrap()
                .join(".memhub/code_index.sqlite")
        );
    }
    assert_eq!(
        alpha["head"], beta["head"],
        "worktrees share committed HEAD"
    );
    assert_ne!(
        alpha["results"][0]["content"]["indexed_file_sha256"],
        beta["results"][0]["content"]["indexed_file_sha256"],
        "dirty content identity must not collapse to HEAD"
    );

    assert!(
        fixture
            .worktree_a
            .join(".memhub/code_index.sqlite")
            .is_file()
    );
    assert!(
        fixture
            .worktree_b
            .join(".memhub/code_index.sqlite")
            .is_file()
    );
    for worktree in [&fixture.worktree_a, &fixture.worktree_b] {
        assert!(!worktree.join(".memhub/project.sqlite").exists());
        assert!(!worktree.join(".memhub/config.toml").exists());
    }

    let mut server =
        LiveServer::bound_lookup_only(&fixture.launch, &fixture.primary, &fixture.worktree_a);
    let status = server.call(2, "status", json!({}));
    assert_eq!(
        structured(&status)["binding"]["code_root"],
        BoundFixture::canonical(&fixture.worktree_a)
    );
    let recall = server.call(
        3,
        "recall",
        json!({"query": "paired memory marker", "mode": "fts"}),
    );
    let recall_body = structured(&recall);
    assert!(
        recall_body["results"]
            .as_array()
            .is_some_and(|results| !results.is_empty()),
        "{recall}"
    );
    assert_eq!(
        recall_body["binding"]["memory_root"],
        BoundFixture::canonical(&fixture.primary)
    );
    let row = server.call(
        4,
        "get_row",
        json!({"source_type": "fact", "source_id": fixture.fact_id, "scope": "repo"}),
    );
    assert_eq!(structured(&row)["body"], "shared primary project memory");
    assert_eq!(
        structured(&row)["binding"]["code_root"],
        BoundFixture::canonical(&fixture.worktree_a)
    );
    std::fs::write(
        fixture.worktree_a.join("src/lib.rs"),
        "pub fn alpha_refreshed_worktree_marker() {}\n",
    )
    .unwrap();
    let refreshed = server.call(
        5,
        "locate",
        json!({"query": "alpha refreshed worktree marker"}),
    );
    assert!(
        structured(&refreshed)["results"][0]["snippet"]
            .as_str()
            .is_some_and(|snippet| snippet.contains("alpha_refreshed_worktree_marker")),
        "{refreshed}"
    );
    assert_ne!(
        structured(&refreshed)["results"][0]["content"]["indexed_file_sha256"],
        alpha["results"][0]["content"]["indexed_file_sha256"],
        "lookup-only locate must refresh changed tracked code"
    );

    let untracked = server.call(6, "locate", json!({"query": "untracked secret marker"}));
    assert!(
        structured(&untracked)["results"]
            .as_array()
            .unwrap()
            .is_empty(),
        "{untracked}"
    );
    let denied = server.call(
        11,
        "locate",
        json!({"query": "primary policy denied marker"}),
    );
    assert!(
        structured(&denied)["results"]
            .as_array()
            .unwrap()
            .is_empty(),
        "the selected checkout must use the primary deny-list: {denied}"
    );

    for (id, name, arguments, rejected) in [
        (7, "status", json!({"repo_root": "override"}), "repo_root"),
        (
            8,
            "recall",
            json!({"query": "x", "memory_root": "override"}),
            "memory_root",
        ),
        (
            9,
            "get_row",
            json!({"source_type": "fact", "source_id": fixture.fact_id, "code_root": "override"}),
            "code_root",
        ),
        (
            10,
            "locate",
            json!({"query": "x", "root": "override"}),
            "root",
        ),
    ] {
        let reply = server.call(id, name, arguments);
        assert!(
            reply.to_string().contains(rejected),
            "{name} silently accepted unsupported `{rejected}`: {reply}"
        );
        assert!(
            reply["result"]["structuredContent"].is_null(),
            "{name} unexpectedly ran with an unsupported argument: {reply}"
        );
    }
    drop(server);

    let mut full = LiveServer::bound(&fixture.launch, &fixture.primary, &fixture.worktree_a);
    let task_reply = full.call(
        2,
        "task_add",
        json!({"title": "write targets primary memory"}),
    );
    assert_eq!(structured(&task_reply)["status"], "open");
    assert_eq!(structured(&task_reply)["actor"], "codex");
    assert_eq!(structured(&task_reply)["actor_raw"], "codex");
    let archive_refusal = full.call(
        3,
        "archive_transcript",
        json!({
            "agent": "codex",
            "session_id": "codex:00000000-0000-0000-0000-000000000000"
        }),
    );
    assert_eq!(structured(&archive_refusal)["archived"], false);
    assert!(
        structured(&archive_refusal)["reason"]
            .as_str()
            .is_some_and(|reason| reason.contains("confirm=true")),
        "{archive_refusal}"
    );
    drop(full);

    let conn = rusqlite::Connection::open(fixture.primary.join(".memhub/project.sqlite")).unwrap();
    let task_exists: bool = conn
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM tasks \
             WHERE title = 'write targets primary memory' AND status = 'open')",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert!(task_exists);

    let memory_alias = fixture.primary.join(".");
    let code_alias = fixture.primary.join(".");
    let mut primary_server =
        LiveServer::bound_lookup_only(&fixture.launch, &memory_alias, &code_alias);
    let primary = primary_server.call(2, "locate", json!({"query": "primary checkout marker"}));
    let primary = structured(&primary);
    assert_eq!(
        primary["binding"]["repository_relationship"],
        "same_checkout"
    );
    assert!(
        primary["results"][0]["snippet"]
            .as_str()
            .unwrap()
            .contains("primary_checkout_marker")
    );
}

#[test]
fn lookup_only_status_preserves_pending_proposal_expiry() {
    let temp = tempdir().unwrap();
    init::run(temp.path()).unwrap();
    let pending_id = pending_write::propose_fact(
        temp.path(),
        "old-proposal",
        "blocked from becoming durable",
        "expire through maintained open",
        "codex",
        "codex",
        "{}",
    )
    .unwrap();

    let mut server = LiveServer::lookup_only(temp.path());
    let conn = rusqlite::Connection::open(temp.path().join(".memhub/project.sqlite")).unwrap();
    conn.execute(
        "UPDATE pending_writes SET created_at = datetime('now', '-45 days') WHERE id = ?1",
        [pending_id],
    )
    .unwrap();
    drop(conn);

    let status = server.call(2, "status", json!({}));
    assert_eq!(structured(&status)["pending_writes"], 0, "{status}");
    drop(server);

    let conn = rusqlite::Connection::open(temp.path().join(".memhub/project.sqlite")).unwrap();
    let (proposal_status, reviewed_at): (String, Option<String>) = conn
        .query_row(
            "SELECT status, reviewed_at FROM pending_writes WHERE id = ?1",
            [pending_id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap();
    assert_eq!(proposal_status, "expired");
    assert!(reviewed_at.is_some());
    let actor: String = conn
        .query_row(
            "SELECT actor FROM writes_log \
             WHERE table_name = 'pending_writes' AND action = 'update' \
             ORDER BY id DESC LIMIT 1",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(actor, "review:auto_expire");
}

#[test]
fn paired_launch_rejects_unrelated_missing_and_changed_roots() {
    let fixture = BoundFixture::new();
    let unrelated = fixture._temp.path().join("unrelated");
    std::fs::create_dir_all(&unrelated).unwrap();
    git(&unrelated, &["init"]);

    let output = Command::new(memhub_bin())
        .args([
            "serve",
            "--profile",
            "lookup-only",
            "--memory-root",
            fixture.primary.to_str().unwrap(),
            "--code-root",
            unrelated.to_str().unwrap(),
        ])
        .current_dir(&fixture.launch)
        .env("HOME", fixture._temp.path().join("home-unrelated"))
        .env("USERPROFILE", fixture._temp.path().join("home-unrelated"))
        .output()
        .unwrap();
    assert!(!output.status.success());
    assert!(
        String::from_utf8_lossy(&output.stderr).contains("unrelated Git repositories"),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );

    let removed = fixture._temp.path().join("removed-worktree");
    git(
        &fixture.primary,
        &[
            "worktree",
            "add",
            "--detach",
            removed.to_str().unwrap(),
            "HEAD",
        ],
    );
    git(
        &fixture.primary,
        &["worktree", "remove", "--force", removed.to_str().unwrap()],
    );
    let output = Command::new(memhub_bin())
        .args([
            "serve",
            "--profile",
            "lookup-only",
            "--memory-root",
            fixture.primary.to_str().unwrap(),
            "--code-root",
            removed.to_str().unwrap(),
        ])
        .current_dir(&fixture.launch)
        .env("HOME", fixture._temp.path().join("home-missing"))
        .env("USERPROFILE", fixture._temp.path().join("home-missing"))
        .output()
        .unwrap();
    assert!(!output.status.success());
    assert!(
        String::from_utf8_lossy(&output.stderr).contains("cannot be resolved"),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );

    let mut server =
        LiveServer::bound_lookup_only(&fixture.launch, &fixture.primary, &fixture.worktree_b);
    assert_eq!(structured(&server.call(2, "status", json!({})))["facts"], 1);
    let moved = fixture._temp.path().join("worktree-b-moved");
    std::fs::rename(&fixture.worktree_b, &moved).unwrap();
    std::fs::create_dir(&fixture.worktree_b).unwrap();
    let changed = server.call(3, "status", json!({}));
    assert!(
        changed.to_string().contains("replaced after server launch"),
        "{changed}"
    );
    assert!(changed["result"]["structuredContent"].is_null());
}

#[cfg(any(unix, windows))]
#[test]
fn paired_launch_refuses_cache_directory_alias_without_touching_target() {
    let fixture = BoundFixture::new();
    let primary_before = locate_fts(&fixture.primary, "primary checkout marker", false);
    assert_eq!(primary_before.results.len(), 1);
    let mut server = LiveServer::bound(&fixture.launch, &fixture.primary, &fixture.worktree_a);
    assert_eq!(structured(&server.call(2, "status", json!({})))["facts"], 1);

    create_directory_alias(
        &fixture.primary.join(".memhub"),
        &fixture.worktree_a.join(".memhub"),
    );
    let refused = server.call(3, "locate", json!({"query": "alpha dirty worktree marker"}));
    assert!(
        refused.to_string().contains("code cache storage invalid"),
        "{refused}"
    );
    assert!(refused.to_string().contains("metadata directory"));
    let direct = locate(
        &fixture.worktree_a,
        LocateOptions {
            query: "alpha dirty worktree marker".to_string(),
            limit: 10,
            use_reranker: false,
            no_refresh: false,
        },
    )
    .unwrap_err();
    assert!(direct.to_string().contains("code cache storage invalid"));
    drop(server);

    let leaked = locate_fts(&fixture.primary, "alpha dirty worktree marker", true);
    assert!(leaked.results.is_empty(), "{:?}", leaked.results);
    let primary_after = locate_fts(&fixture.primary, "primary checkout marker", true);
    assert_eq!(primary_after.results.len(), 1);
    assert!(
        primary_after.results[0]
            .snippet
            .contains("primary_checkout_marker")
    );
}

#[cfg(any(unix, windows))]
#[test]
fn paired_launch_refuses_hard_linked_cache_db_without_touching_target() {
    let fixture = BoundFixture::new();
    let primary_before = locate_fts(&fixture.primary, "primary checkout marker", false);
    assert_eq!(primary_before.results.len(), 1);
    let mut server = LiveServer::bound(&fixture.launch, &fixture.primary, &fixture.worktree_a);
    assert_eq!(structured(&server.call(2, "status", json!({})))["facts"], 1);
    let primary_db = code_index::code_index_db_path(&fixture.primary);
    let primary_db_before = std::fs::read(&primary_db).unwrap();
    let worktree_metadata = fixture.worktree_a.join(".memhub");
    std::fs::create_dir(&worktree_metadata).unwrap();
    let worktree_db = worktree_metadata.join(code_index::CODE_INDEX_DB_FILENAME);
    std::fs::hard_link(&primary_db, &worktree_db).expect("create code-index hard link");

    let refused = server.call(3, "locate", json!({"query": "alpha dirty worktree marker"}));
    assert!(
        refused.to_string().contains("code cache storage invalid"),
        "{refused}"
    );
    assert!(refused.to_string().contains("hard links"));
    let direct = locate(
        &fixture.worktree_a,
        LocateOptions {
            query: "alpha dirty worktree marker".to_string(),
            limit: 10,
            use_reranker: false,
            no_refresh: false,
        },
    )
    .unwrap_err();
    assert!(direct.to_string().contains("hard links"));
    assert_eq!(std::fs::read(&primary_db).unwrap(), primary_db_before);
    drop(server);

    std::fs::remove_file(worktree_db).unwrap();
    let leaked = locate_fts(&fixture.primary, "alpha dirty worktree marker", true);
    assert!(leaked.results.is_empty(), "{:?}", leaked.results);
    let primary_after = locate_fts(&fixture.primary, "primary checkout marker", true);
    assert_eq!(primary_after.results.len(), 1);
}

#[cfg(any(unix, windows))]
#[test]
fn paired_launch_refuses_indirect_primary_memory_metadata() {
    let fixture = BoundFixture::new();
    let mut server = LiveServer::bound(&fixture.launch, &fixture.primary, &fixture.worktree_a);
    assert_eq!(structured(&server.call(2, "status", json!({})))["facts"], 1);
    let relocated = fixture._temp.path().join("relocated-primary-memory");
    std::fs::rename(fixture.primary.join(".memhub"), &relocated).unwrap();
    let db_path = relocated.join("project.sqlite");
    let before = std::fs::read(&db_path).unwrap();
    create_directory_alias(&relocated, &fixture.primary.join(".memhub"));

    let refused = server.call(3, "status", json!({}));
    assert!(
        refused.to_string().contains("memory storage invalid"),
        "{refused}"
    );
    assert!(refused.to_string().contains("metadata directory"));
    assert_eq!(std::fs::read(&db_path).unwrap(), before);
}

#[cfg(any(unix, windows))]
#[test]
fn paired_launch_refuses_hard_linked_primary_memory_db() {
    let fixture = BoundFixture::new();
    let other = fixture._temp.path().join("other-memory");
    std::fs::create_dir(&other).unwrap();
    init::run(&other).unwrap();
    let other_db = other.join(".memhub/project.sqlite");
    let other_before = std::fs::read(&other_db).unwrap();

    let mut server = LiveServer::bound(&fixture.launch, &fixture.primary, &fixture.worktree_a);
    assert_eq!(structured(&server.call(2, "status", json!({})))["facts"], 1);
    let primary_db = fixture.primary.join(".memhub/project.sqlite");
    std::fs::remove_file(&primary_db).unwrap();
    std::fs::hard_link(&other_db, &primary_db).expect("create project DB hard link");

    let refused = server.call(3, "status", json!({}));
    assert!(
        refused.to_string().contains("memory storage invalid"),
        "{refused}"
    );
    assert!(refused.to_string().contains("hard links"));
    assert_eq!(std::fs::read(&other_db).unwrap(), other_before);
}

#[test]
fn ordinary_launches_keep_subdirectories_and_refuse_nested_checkout_drift() {
    let memory_only = tempdir().unwrap();
    init::run(memory_only.path()).unwrap();
    let subdir = memory_only.path().join("subdir");
    std::fs::create_dir(&subdir).unwrap();
    let [initialized, _] = antigravity_tail();
    let replies = replay(
        &subdir,
        &[
            antigravity_initialize(),
            initialized,
            json!({"jsonrpc":"2.0","id":4,"method":"tools/call","params":{"name":"status","arguments":{}}}),
            json!({"jsonrpc":"2.0","id":5,"method":"tools/call","params":{"name":"status"}}),
        ],
        &[2, 4, 5],
    );
    assert_eq!(
        replies[&4]["result"]["structuredContent"]["binding"]["repository_relationship"],
        "memory_only"
    );
    assert_eq!(
        replies[&5]["result"]["structuredContent"]["binding"]["repository_relationship"],
        "memory_only"
    );

    let fixture = BoundFixture::new();
    let nested = fixture.primary.join("nested-worktree");
    git(
        &fixture.primary,
        &[
            "worktree",
            "add",
            "--detach",
            nested.to_str().unwrap(),
            "HEAD",
        ],
    );
    let output = Command::new(memhub_bin())
        .arg("serve")
        .current_dir(&nested)
        .env("HOME", fixture._temp.path().join("home-nested"))
        .env("USERPROFILE", fixture._temp.path().join("home-nested"))
        .output()
        .unwrap();
    assert!(!output.status.success(), "{output:?}");
    assert!(
        String::from_utf8_lossy(&output.stderr).contains("ancestor-checkout code"),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn sync_forks_surface_baseline_diagnostics_through_cli_and_mcp() {
    use memhub::{commands::sync, db};

    fn repo() -> tempfile::TempDir {
        let temp = tempdir().unwrap();
        init::run(temp.path()).unwrap();
        let ctx = db::open_project(temp.path()).unwrap();
        let mut cfg = ctx.config.clone();
        cfg.sync.enabled = true;
        cfg.sync.project_id = "sync-baseline-test".into();
        cfg.save(&ctx.paths.config_path).unwrap();
        temp
    }

    fn cli(repo: &std::path::Path, args: &[&str]) -> std::process::Output {
        Command::new(memhub_bin())
            .args(args)
            .current_dir(repo)
            .env("HOME", repo.join(".test-home"))
            .env("USERPROFILE", repo.join(".test-home"))
            .output()
            .unwrap()
    }

    let local = repo();
    for n in 0..4 {
        fact::add(
            local.path(),
            &format!("local-{n}"),
            "keep",
            "user",
            "cli:user",
        )
        .unwrap();
    }
    let baseline = local.path().join("baseline");
    sync::snapshot(local.path(), &baseline, false).unwrap();
    sync::commit(local.path(), &baseline).unwrap();
    let marker_path = local.path().join(".memhub/sync_marker.json");
    let marker_before = std::fs::read(&marker_path).unwrap();
    let before = sync::LogicalVersion::read(&db::open_project(local.path()).unwrap().conn).unwrap();

    // Independent histories with fewer, equal, and more audit writes.
    for facts in [1, 4, 5] {
        let fork = repo();
        for n in 0..facts {
            fact::add(
                fork.path(),
                &format!("fork-{n}"),
                "unique",
                "user",
                "cli:user",
            )
            .unwrap();
        }
        let remote = fork.path().join("remote");
        let summary = sync::snapshot(fork.path(), &remote, false).unwrap();
        let manifest_before = std::fs::read(&summary.manifest_path).unwrap();
        let snapshot_before = std::fs::read(&summary.snapshot_path).unwrap();
        let remote_arg = remote.to_str().unwrap();
        let expected = if facts <= 4 {
            "diverged"
        } else {
            "drive_ahead"
        };

        let output = cli(local.path(), &["sync", "check", remote_arg, "--json"]);
        assert!(output.status.success(), "{:?}", output);
        let check: Value = serde_json::from_slice(&output.stdout).unwrap();
        assert_eq!(check["verdict"], expected);
        assert!(check["baseline_warning"].is_string());

        let output = cli(local.path(), &["sync", "check", remote_arg]);
        assert!(output.status.success());
        let human = String::from_utf8(output.stdout).unwrap();
        assert!(
            human.contains(check["baseline_warning"].as_str().unwrap()),
            "{human}"
        );

        let output = cli(
            local.path(),
            &["sync", "check", remote_arg, "--diff", "--json"],
        );
        assert!(output.status.success(), "{:?}", output);
        let detail: Value = serde_json::from_slice(&output.stdout).unwrap();
        if facts <= 4 {
            assert!(detail["diff"]["local"].is_null(), "{detail}");
            assert!(detail["diff"]["remote"].is_null(), "{detail}");
            assert!(detail["diff"]["unavailable_reason"].is_string(), "{detail}");
        } else {
            // This focused guard cannot prove that the higher-counter
            // fork shares the baseline: only its last write is shown.
            assert!(detail["diff"]["unavailable_reason"].is_null());
            assert_eq!(detail["diff"]["remote"]["writes_since_baseline"], 1);
            assert!(
                check["baseline_warning"]
                    .as_str()
                    .unwrap()
                    .contains("higher audit counters")
            );
        }

        let [initialized, _] = antigravity_tail();
        let replies = replay(
            local.path(),
            &[
                antigravity_initialize(),
                initialized,
                json!({"jsonrpc":"2.0","id":10,"method":"tools/call","params":{"name":"sync_check","arguments":{"remote":remote_arg}}}),
                json!({"jsonrpc":"2.0","id":11,"method":"tools/call","params":{"name":"sync_adopt","arguments":{"remote":remote_arg}}}),
                json!({"jsonrpc":"2.0","id":12,"method":"tools/call","params":{"name":"sync_snapshot","arguments":{"remote":remote_arg}}}),
            ],
            &[2, 10, 11, 12],
        );
        let mcp_check = &replies[&10]["result"]["structuredContent"];
        assert_eq!(
            mcp_check["verdict"],
            if facts <= 4 {
                "diverged"
            } else {
                "drive-ahead"
            }
        );
        assert_eq!(mcp_check["baseline_warning"], check["baseline_warning"]);
        let refusal = &replies[&11]["result"]["structuredContent"];
        assert_eq!(refusal["adopted"], false);
        assert_eq!(refusal["verdict"], mcp_check["verdict"]);
        assert_eq!(refusal["baseline_warning"], check["baseline_warning"]);
        assert!(refusal["reason"].as_str().unwrap().contains("confirm=true"));
        assert!(
            replies[&12]["error"]["message"]
                .as_str()
                .is_some_and(|message| message.contains("refusing to overwrite")),
            "{}",
            replies[&12]
        );

        assert_eq!(
            std::fs::read(&summary.manifest_path).unwrap(),
            manifest_before
        );
        assert_eq!(
            std::fs::read(&summary.snapshot_path).unwrap(),
            snapshot_before
        );
        assert_eq!(std::fs::read(&marker_path).unwrap(), marker_before);
        assert_eq!(
            sync::LogicalVersion::read(&db::open_project(local.path()).unwrap().conn).unwrap(),
            before
        );
    }
}

// The exact lines Antigravity CLI (agy 1.4.7) was observed sending (issue #419).
fn antigravity_discover() -> Value {
    json!({"jsonrpc":"2.0","id":1,"method":"server/discover","params":{"_meta":{"io.modelcontextprotocol/clientCapabilities":{"elicitation":{"form":{},"url":{}},"roots":{"listChanged":true}},"io.modelcontextprotocol/clientInfo":{"name":"antigravity-client","version":"v1.0.0"},"io.modelcontextprotocol/protocolVersion":"2026-07-28"}}})
}

fn antigravity_initialize() -> Value {
    json!({"jsonrpc":"2.0","id":2,"method":"initialize","params":{"clientInfo":{"name":"antigravity-client","version":"v1.0.0"},"protocolVersion":"2025-11-25","capabilities":{"elicitation":{"form":{},"url":{}},"roots":{"listChanged":true}}}})
}

fn antigravity_tail() -> [Value; 2] {
    [
        json!({"jsonrpc":"2.0","method":"notifications/initialized","params":{}}),
        json!({"jsonrpc":"2.0","id":3,"method":"tools/list","params":{}}),
    ]
}

fn roots_list_changed() -> Value {
    json!({"jsonrpc":"2.0","method":"notifications/roots/list_changed","params":{}})
}

/// Asserts the discover probe got method-not-found and the rest of the
/// session matches a client that opened directly with `initialize`.
fn assert_matches_direct_initialize(
    repo: &std::path::Path,
    replies: &std::collections::HashMap<i64, Value>,
) {
    assert_eq!(
        replies[&1]["error"]["code"],
        json!(-32601),
        "server/discover must get method-not-found: {}",
        replies[&1]
    );

    let [initialized, list_tools] = antigravity_tail();
    let direct = replay(
        repo,
        &[antigravity_initialize(), initialized, list_tools],
        &[2, 3],
    );
    assert_eq!(replies[&2], direct[&2], "initialize result differs");
    let tools = replies[&3]["result"]["tools"]
        .as_array()
        .expect("tools array");
    assert!(
        tools.iter().any(|t| t["name"] == json!("recall")),
        "tool list is missing recall: {tools:?}"
    );
    assert_eq!(replies[&3], direct[&3], "tool list differs");
}

#[test]
fn antigravity_discover_then_initialize_gets_full_tool_list() {
    let temp = tempdir().expect("tempdir");
    init::run(temp.path()).expect("init");

    let [initialized, list_tools] = antigravity_tail();
    let replies = replay(
        temp.path(),
        &[
            antigravity_discover(),
            antigravity_initialize(),
            initialized,
            list_tools,
        ],
        &[1, 2, 3],
    );
    assert_matches_direct_initialize(temp.path(), &replies);
}

#[test]
fn antigravity_roots_notifications_before_handshake_keep_session() {
    let temp = tempdir().expect("tempdir");
    init::run(temp.path()).expect("init");

    let [initialized, list_tools] = antigravity_tail();
    let replies = replay(
        temp.path(),
        &[
            antigravity_discover(),
            roots_list_changed(),
            antigravity_initialize(),
            roots_list_changed(),
            initialized,
            list_tools,
        ],
        &[1, 2, 3],
    );
    assert_matches_direct_initialize(temp.path(), &replies);
}

#[test]
fn antigravity_discover_error_is_consistent_after_initialize() {
    let temp = tempdir().unwrap();
    init::run(temp.path()).unwrap();
    let [initialized, list_tools] = antigravity_tail();
    let mut after = antigravity_discover();
    after["id"] = json!(4);
    let replies = replay(
        temp.path(),
        &[
            antigravity_discover(),
            antigravity_initialize(),
            initialized,
            after,
            list_tools,
        ],
        &[1, 2, 3, 4],
    );
    assert_eq!(replies[&1]["error"]["code"], -32601);
    assert_eq!(replies[&1]["error"], replies[&4]["error"]);
}

#[test]
fn tool_requests_still_require_stdio_initialize() {
    let temp = tempdir().unwrap();
    init::run(temp.path()).unwrap();
    let mut child = Command::new(memhub_bin())
        .arg("serve")
        .current_dir(temp.path())
        .env("HOME", temp.path().join(".test-home"))
        .env("USERPROFILE", temp.path().join(".test-home"))
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut stdin = child.stdin.take().unwrap();
    let list = json!({"jsonrpc":"2.0","id":1,"method":"tools/list","params":{}});
    writeln!(stdin, "{list}").unwrap();
    // Keep stdin open so EOF cannot masquerade as refusal of the request.
    if child
        .wait_timeout(Duration::from_secs(60))
        .unwrap()
        .is_none()
    {
        let _ = child.kill();
        let _ = child.wait();
        panic!("server did not reject the pre-initialize tool request while stdin was open");
    }
    drop(stdin);
    let output = child.wait_with_output().unwrap();
    assert!(!output.status.success());
    assert!(output.stdout.is_empty(), "{:?}", output.stdout);
}

#[test]
fn legacy_initialize_preserves_base_versions_and_capabilities() {
    let temp = tempdir().unwrap();
    init::run(temp.path()).unwrap();
    for args in [
        vec![],
        vec!["--profile".to_string(), "lookup-only".to_string()],
    ] {
        for (requested, expected) in [("2026-07-28", "2026-07-28"), ("2099-01-01", "2025-11-25")] {
            let mut initialize = antigravity_initialize();
            initialize["params"]["protocolVersion"] = json!(requested);
            let [initialized, list] = antigravity_tail();
            let ping = json!({"jsonrpc":"2.0","id":4,"method":"ping"});
            let inline = json!({"jsonrpc":"2.0","id":5,"method":"tools/list","params":{
                "_meta":{"io.modelcontextprotocol/protocolVersion":"2026-07-28"}
            }});
            let replies = replay_with_serve_args(
                temp.path(),
                &args,
                &[initialize, initialized, list, ping, inline],
                &[2, 3, 4, 5],
            );
            let result = &replies[&2]["result"];
            assert_eq!(result["protocolVersion"], expected, "{args:?}: {requested}");
            assert_eq!(result["capabilities"], json!({"tools": {}}));
            assert!(replies[&3]["result"]["tools"].is_array());
            assert_eq!(replies[&4]["result"], json!({}));
            assert_eq!(replies[&5]["error"]["code"], -32022);
        }
    }
}

#[test]
fn legacy_initialize_keeps_requested_version_in_provenance() {
    let temp = tempdir().unwrap();
    init::run(temp.path()).unwrap();
    let mut initialize = antigravity_initialize();
    initialize["params"]["protocolVersion"] = json!("2026-07-28");
    let [initialized, _] = antigravity_tail();
    let fact = json!({"jsonrpc":"2.0","id":4,"method":"tools/call","params":{"name":"propose_fact","arguments":{"key":"test-version-echo","value":"fixture only","rationale":"Keep requested version"}}});
    let replies = replay(temp.path(), &[initialize, initialized, fact], &[2, 4]);
    assert_eq!(replies[&2]["result"]["protocolVersion"], "2026-07-28");
    assert_eq!(structured(&replies[&4])["actor"], "antigravity");
    let ctx = memhub::db::open_project(temp.path()).unwrap();
    let provenance: String = ctx
        .conn
        .query_row(
            "SELECT provenance_json FROM pending_writes WHERE status = 'pending'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(
        serde_json::from_str::<Value>(&provenance).unwrap()["protocol_version"],
        "2026-07-28"
    );
}

#[test]
fn antigravity_proposals_keep_identity_and_wait_for_acceptance() {
    let temp = tempdir().unwrap();
    init::run(temp.path()).unwrap();
    let [initialized, _] = antigravity_tail();
    let fact = json!({"jsonrpc":"2.0","id":4,"method":"tools/call","params":{"name":"propose_fact","arguments":{"key":"test-antigravity","value":"fixture only","rationale":"Review this fixture"}}});
    let decision = json!({"jsonrpc":"2.0","id":5,"method":"tools/call","params":{"name":"propose_decision","arguments":{"title":"Review this Antigravity fixture","rationale":"Keep it pending"}}});
    let replies = replay(
        temp.path(),
        &[
            antigravity_discover(),
            antigravity_initialize(),
            initialized,
            fact,
            decision,
        ],
        &[1, 2, 4, 5],
    );
    for id in [4, 5] {
        let body = &replies[&id]["result"]["structuredContent"];
        assert_eq!(body["status"], "pending", "{:?}", replies[&id]);
        assert_eq!(body["actor"], "antigravity");
        assert_eq!(body["actor_raw"], "antigravity-client");
    }
    let ctx = memhub::db::open_project(temp.path()).unwrap();
    let mut statement = ctx.conn.prepare("SELECT actor, actor_raw, provenance_json FROM pending_writes WHERE status = 'pending' ORDER BY id").unwrap();
    let rows: Vec<(String, String, String)> = statement
        .query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))
        .unwrap()
        .map(Result::unwrap)
        .collect();
    assert_eq!(rows.len(), 2);
    for (actor, raw, provenance) in rows {
        assert_eq!(actor, "antigravity");
        assert_eq!(raw, "antigravity-client");
        assert_eq!(
            serde_json::from_str::<Value>(&provenance).unwrap()["client_name"],
            "antigravity-client"
        );
    }
    for table in ["facts", "decisions"] {
        let count: i64 = ctx
            .conn
            .query_row(&format!("SELECT COUNT(*) FROM {table}"), [], |row| {
                row.get(0)
            })
            .unwrap();
        assert_eq!(
            count, 0,
            "a proposal must not become a durable {table} row before acceptance"
        );
    }
}

// Tiny helper to keep the spawn loop terminating on timeout. Avoid pulling
// in the `wait_timeout` crate; do it with a manual poll loop.
trait WaitTimeoutExt {
    fn wait_timeout(&mut self, dur: Duration) -> std::io::Result<Option<std::process::ExitStatus>>;
}

impl WaitTimeoutExt for std::process::Child {
    fn wait_timeout(&mut self, dur: Duration) -> std::io::Result<Option<std::process::ExitStatus>> {
        let start = std::time::Instant::now();
        loop {
            if let Some(status) = self.try_wait()? {
                return Ok(Some(status));
            }
            if start.elapsed() >= dur {
                return Ok(None);
            }
            std::thread::sleep(Duration::from_millis(50));
        }
    }
}
