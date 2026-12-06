use super::*;

fn add(f: &Fixture, path: &str) -> Value {
    f.json(&["doc", "add", "--json", "--", path])
}

fn listed(f: &Fixture, id: i64) -> Value {
    f.json(&["doc", "ls", "--json"])["docs"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["id"] == id)
        .unwrap()
        .clone()
}

fn old_key(f: &Fixture, file: &str, id: i64) -> PathBuf {
    let path = fs::canonicalize(f.repo.join(file)).unwrap();
    f.db()
        .execute(
            "UPDATE documents SET path = ?1 WHERE id = ?2",
            params![path.to_str(), id],
        )
        .unwrap();
    path
}

fn snapshot(f: &Fixture) -> (Vec<String>, Vec<String>) {
    let db = f.db();
    let rows = |sql| {
        db.prepare(sql)
            .unwrap()
            .query_map([], |r| r.get(0))
            .unwrap()
            .collect::<rusqlite::Result<Vec<_>>>()
            .unwrap()
    };
    (
        rows(
            "SELECT json_array(id, project_id, title, content_hash, byte_len, source,
                        ingested_at, archived_at, archived_reason) FROM documents ORDER BY id",
        ),
        rows(
            "SELECT json_array(id, project_id, doc_id, ord, heading_path, body, created_at)
             FROM doc_chunks ORDER BY id",
        ),
    )
}

fn move_checkout(f: &mut Fixture, name: &str) {
    let new = f.temp.path().join(name);
    fs::rename(&f.repo, &new).unwrap();
    f.repo = new;
}

fn document_sources(f: &Fixture) -> Value {
    f.json(&["doctor", "--json"])["doctor"]["checks"]
        .as_array()
        .unwrap()
        .iter()
        .find(|check| check["id"] == "document_sources")
        .unwrap()
        .clone()
}

#[test]
fn doc_relocation_cli_moves_twice_preserving_snapshots_until_normal_refresh() {
    let mut f = Fixture::new();
    fs::create_dir(f.repo.join("guides")).unwrap();
    fs::write(
        f.repo.join("guides/steady.md"),
        "# Steady\n\nanchor evidence",
    )
    .unwrap();
    fs::write(f.repo.join("edited.md"), "# Original\n\nvelvetplatypus").unwrap();
    let external = f.temp.path().canonicalize().unwrap().join("outside.md");
    fs::write(&external, "# External\n\nouter evidence").unwrap();
    let steady = add(&f, "guides/steady.md");
    let edited = add(&f, "edited.md");
    let outside = add(&f, external.to_str().unwrap());
    assert_eq!(steady["path"], "guides/steady.md");
    assert_eq!(edited["path"], "edited.md");
    assert_eq!(
        outside["path"],
        external.canonicalize().unwrap().to_str().unwrap()
    );

    // A still-reachable legacy absolute key remains the same row until
    // explicitly repaired; re-adding does not silently normalize it.
    let steady_id = steady["id"].as_i64().unwrap();
    let edited_id = edited["id"].as_i64().unwrap();
    let old_root = f.repo.canonicalize().unwrap();
    let old_steady = old_key(&f, "guides/steady.md", steady_id);
    let old_edited = old_key(&f, "edited.md", edited_id);
    let again = add(&f, "guides/steady.md");
    assert_eq!(again["id"], steady_id);
    assert_eq!(again["status"], "unchanged");
    assert_eq!(again["path"], old_steady.to_str().unwrap());
    let before = snapshot(&f);

    move_checkout(&mut f, "moved");
    // The old location can be partially recreated; the unchanged nested
    // document still corroborates the same former root for the edited one.
    fs::create_dir_all(old_root.join("guides")).unwrap();
    fs::write(f.repo.join("edited.md"), "# Edited\n\ncopperotter").unwrap();
    let check = document_sources(&f);
    assert_eq!(check["status"], "warn");
    assert_eq!(
        check["message"],
        "0 checkout-relative, 3 absolute; 2 unavailable (2 possible relocations)"
    );
    let strict = f.run(&["doctor", "--strict", "--json"]);
    assert_eq!(strict.status.code(), Some(1));
    let strict: Value = serde_json::from_slice(&strict.stdout).unwrap();
    assert!(
        strict["doctor"]["checks"]
            .as_array()
            .unwrap()
            .contains(&check)
    );
    let scan = f.scan();
    for (id, file) in [(steady_id, "guides/steady.md"), (edited_id, "edited.md")] {
        let item = row_item(&scan, "out_of_date_document", id);
        assert_eq!(item["actions"].as_array().unwrap().len(), 1);
        assert_eq!(item["actions"][0]["action"], "keep");
        assert!(item["reason"].as_str().unwrap().contains("repair-paths"));
        let outcome = f.run(&["doc", "add", "--", file]);
        assert!(!outcome.status.success());
        assert!(String::from_utf8_lossy(&outcome.stderr).contains("repair-paths"));
    }
    let list_before = f.json(&["doc", "ls", "--json"]);
    assert_eq!(list_before["docs"][1]["path"], old_edited.to_str().unwrap());
    assert_eq!(snapshot(&f), before);

    let preview = || f.json(&["doc", "repair-paths", "--json"]);
    let plan = preview();
    assert_eq!(plan["previous_root"], old_root.to_str().unwrap());
    assert_eq!(plan["changes"][0]["to"], "guides/steady.md");
    assert_eq!(plan["changes"][0]["file_changed"], false);
    assert_eq!(plan["changes"][1]["to"], "edited.md");
    assert_eq!(plan["changes"][1]["file_changed"], true);
    assert_eq!(plan["applied"], false);
    assert_eq!(f.json(&["doc", "ls", "--json"]), list_before);

    fs::write(f.repo.join("edited.md"), "# Edited again\n\ncopperotter").unwrap();
    let stale = f.run(&[
        "doc",
        "repair-paths",
        "--confirm",
        plan["confirmation"].as_str().unwrap(),
    ]);
    assert!(!stale.status.success());
    assert!(String::from_utf8_lossy(&stale.stderr).contains("stale"));
    assert_eq!(f.json(&["doc", "ls", "--json"]), list_before);

    let new_plan = preview();
    let applied = f.json(&[
        "doc",
        "repair-paths",
        "--json",
        "--confirm",
        new_plan["confirmation"].as_str().unwrap(),
    ]);
    assert_eq!(applied["applied"], true);
    assert_eq!(applied["changes"], new_plan["changes"]);
    assert_eq!(snapshot(&f), before);
    let shown = f.json(&["doc", "show", "edited.md", "--json"]);
    assert_eq!(shown["id"], edited_id);
    assert!(
        shown["chunks"][0]["body"]
            .as_str()
            .unwrap()
            .contains("velvetplatypus")
    );
    let recalled = f.json(&["recall", "velvetplatypus", "--source-type", "doc", "--json"]);
    assert_eq!(
        recalled["results"][0]["source_id"],
        shown["chunks"][0]["id"]
    );
    assert_eq!(
        document_sources(&f)["message"],
        "2 checkout-relative, 1 absolute; 0 unavailable (0 possible relocations)"
    );

    move_checkout(&mut f, "moved-again");
    let after_move = f.json(&["doc", "repair-paths", "--json"]);
    assert!(after_move["confirmation"].is_null());
    assert_eq!(after_move["changes"], json!([]));
    let moved_path = f.repo.join("edited.md");
    assert_eq!(
        f.json(&["doc", "show", moved_path.to_str().unwrap(), "--json"]),
        shown
    );
    assert_eq!(add(&f, "guides/steady.md")["status"], "unchanged");
    let external_show = f.json(&["doc", "show", external.to_str().unwrap(), "--json"]);
    assert_eq!(external_show["path"], outside["path"]);
    assert_eq!(snapshot(&f), before);
    let scan = f.scan();
    assert_eq!(items(&scan).len(), 1);
    let args = action(
        row_item(&scan, "out_of_date_document", edited_id),
        "re_ingest",
    );
    f.ok(&args);
    let refreshed = f.json(&["doc", "show", "edited.md", "--json"]);
    assert_eq!(refreshed["id"], edited_id);
    assert!(
        refreshed["chunks"][0]["body"]
            .as_str()
            .unwrap()
            .contains("copperotter")
    );
    assert!(items(&f.scan()).is_empty());
}

#[test]
fn doc_relocation_registered_root_survives_refused_adds_and_maintenance() {
    check_registered_root_survives(Fixture::new(), false);
}

#[cfg(windows)]
#[test]
fn doc_relocation_registered_alias_survives_refused_adds_and_maintenance() {
    let mut f = Fixture::new();
    let physical = f.temp.path().join("physical");
    let alias = f.temp.path().join("alias");
    fs::create_dir(&physical).unwrap();
    assert!(
        f.command("cmd")
            .args(["/C", "mklink", "/J"])
            .arg(&alias)
            .arg(&physical)
            .status()
            .unwrap()
            .success()
    );
    fs::rename(&f.repo, physical.join("old")).unwrap();
    f.repo = alias.join("old");
    check_registered_root_survives(f, true);
}

fn check_registered_root_survives(mut f: Fixture, aliased: bool) {
    let key = "only.md";
    fs::write(f.repo.join(key), "# Original snapshot").unwrap();
    let id = add(&f, key)["id"].as_i64().unwrap();
    let legacy = old_key(&f, key, id);
    let former = legacy.parent().unwrap();
    let before = snapshot(&f);
    let roots = |f: &Fixture| -> (String, Option<String>) {
        f.db()
            .query_row(
                "SELECT root_path, former_document_root FROM projects WHERE id = 1",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap()
    };
    if aliased {
        // Set the pre-move metadata explicitly even if a process rewrites
        // the spelling it used to start in the checkout.
        f.db()
            .execute("UPDATE projects SET root_path = ?1", [f.repo.to_str()])
            .unwrap();
    }
    let originally_registered = roots(&f);
    let supplied = f.repo.clone();
    let moved = f.repo.with_file_name("moved");
    fs::rename(&f.repo, &moved).unwrap();
    f.repo = moved;
    fs::write(f.repo.join(key), "# Edited, no other snapshot witness").unwrap();

    let keep_only = |f: &Fixture| {
        let scan = f.scan();
        let item = row_item(&scan, "out_of_date_document", id);
        assert_eq!(item["actions"].as_array().unwrap().len(), 1);
        assert_eq!(item["actions"][0]["action"], "keep");
        assert!(item["reason"].as_str().unwrap().contains("repair-paths"));
    };
    keep_only(&f);
    assert_eq!(roots(&f), originally_registered, "read-only scan");
    let initial = f.json(&["doc", "repair-paths", "--json"]);
    assert_eq!(initial["previous_root"], former.to_str().unwrap());
    assert_eq!(initial["changes"][0]["file_changed"], true);
    for _ in 0..2 {
        let refused = f.run(&["doc", "add", key]);
        assert!(!refused.status.success());
        assert!(String::from_utf8_lossy(&refused.stderr).contains("repair-paths"));
        let (current, saved) = roots(&f);
        assert_eq!(
            fs::canonicalize(current).unwrap(),
            f.repo.canonicalize().unwrap()
        );
        let hint = if aliased {
            former.to_str().unwrap()
        } else {
            originally_registered.0.as_str()
        };
        assert_eq!(saved.as_deref(), Some(hint));
        f.ok(&["status", "--json"]);
        assert!(
            document_sources(&f)["message"]
                .as_str()
                .unwrap()
                .contains("1 possible relocations")
        );
        keep_only(&f);
        assert_eq!(listed(&f, id)["path"], legacy.to_str().unwrap());
        assert_eq!(snapshot(&f), before);
    }
    let mut confirm = vec!["doc", "repair-paths", "--json"];
    let preview = if aliased {
        assert!(!supplied.exists());
        let supplied = supplied.to_str().unwrap();
        let physical = f.json(&[
            "doc",
            "repair-paths",
            "--json",
            "--previous-root",
            former.to_str().unwrap(),
        ]);
        confirm.extend(["--previous-root", supplied]);
        let explicit = f.json(&confirm);
        assert_eq!(explicit["changes"], initial["changes"]);
        assert_eq!(explicit["changes"], physical["changes"]);
        assert_eq!(explicit["changes"][0]["id"], id);
        assert_eq!(explicit["previous_root"], initial["previous_root"]);
        assert_eq!(explicit["confirmation"], physical["confirmation"]);
        assert!(explicit["confirmation"].is_string());
        let bad = f.run(&[
            "doc",
            "repair-paths",
            "--previous-root",
            f.repo.to_str().unwrap(),
        ]);
        assert!(!bad.status.success());
        assert!(String::from_utf8_lossy(&bad.stderr).contains("differ from the current checkout"));
        assert_eq!(snapshot(&f), before);
        explicit
    } else {
        initial
    };
    confirm.extend(["--confirm", preview["confirmation"].as_str().unwrap()]);
    let applied = f.json(&confirm);
    assert_eq!(applied["applied"], true);
    assert_eq!(listed(&f, id)["path"], key);
    assert_eq!(snapshot(&f), before);
    assert_eq!(roots(&f).1, None, "hint no longer needed after repair");
}

#[test]
fn doc_relocation_between_parent_and_child_allows_inferred_and_explicit_roots() {
    for into_child in [true, false] {
        let mut f = Fixture::new();
        if !into_child {
            let parent = f.temp.path().join("parent");
            fs::create_dir(&parent).unwrap();
            let child = parent.join("child");
            fs::rename(&f.repo, &child).unwrap();
            f.repo = child;
        }
        let file = "docs/guide.md";
        fs::create_dir(f.repo.join("docs")).unwrap();
        fs::write(f.repo.join(file), "# Same snapshot").unwrap();
        let id = add(&f, file)["id"].as_i64().unwrap();
        let old_root = f.repo.canonicalize().unwrap();
        let old_file = old_key(&f, file, id);
        let new = if into_child {
            f.repo.join("child")
        } else {
            f.repo.parent().unwrap().to_owned()
        };
        move_checkout(&mut f, "staging");
        if into_child {
            fs::create_dir(new.parent().unwrap()).unwrap();
        } else {
            fs::remove_dir(&new).unwrap();
        }
        fs::rename(&f.repo, &new).unwrap();
        f.repo = new;
        assert!(!old_file.exists());

        let args = ["doc", "repair-paths", "--json"];
        let inferred = f.json(&args);
        assert_eq!(inferred["previous_root"], old_root.to_str().unwrap());
        assert_eq!(inferred["changes"][0]["to"], file);
        let old = ["--previous-root", old_root.to_str().unwrap()];
        let args = [args.as_slice(), &old].concat();
        let explicit = f.json(&args);
        assert_eq!(explicit["changes"], inferred["changes"]);
        let checkout = f.repo.canonicalize().unwrap();
        let same = f.run(&[
            "doc",
            "repair-paths",
            "--previous-root",
            checkout.to_str().unwrap(),
        ]);
        assert!(!same.status.success());
        assert!(String::from_utf8_lossy(&same.stderr).contains("must differ"));
        let scan = f.scan();
        let item = row_item(&scan, "out_of_date_document", id);
        assert_eq!(item["actions"].as_array().unwrap().len(), 1);
        assert_eq!(item["actions"][0]["action"], "keep");
        let duplicate = f.run(&["doc", "add", file]);
        assert!(!duplicate.status.success());
        assert!(String::from_utf8_lossy(&duplicate.stderr).contains("repair-paths"));

        // The maintained add above updates projects.root_path. Restore its
        // stale value to check the repair entry point's narrower binding.
        f.db()
            .execute("UPDATE projects SET root_path = ?1", [old_root.to_str()])
            .unwrap();
        let before = snapshot(&f);
        let result = f
            .command(env!("CARGO_BIN_EXE_memhub"))
            .current_dir(f.repo.join("docs"))
            .args(args)
            .args(["--confirm", explicit["confirmation"].as_str().unwrap()])
            .output()
            .unwrap();
        assert!(result.status.success(), "{result:?}");
        let result: Value = serde_json::from_slice(&result.stdout).unwrap();
        assert_eq!(result["applied"], true);
        assert_eq!(result["changes"], explicit["changes"]);
        assert_eq!(snapshot(&f), before);
        let registered_root: String = f
            .db()
            .query_row("SELECT root_path FROM projects", [], |row| row.get(0))
            .unwrap();
        assert_eq!(Some(registered_root.as_str()), old_root.to_str());
    }
}

#[test]
fn doc_relocation_explicit_root_leaves_ambiguous_missing_conflicting_and_redirected_paths() {
    let mut f = Fixture::new();
    let canonical_root = f.repo.canonicalize().unwrap();
    // Real ingestion used canonical keys. On macOS the fixture path can
    // start with /var while that same directory canonicalizes to /private/var.
    let other_root = canonical_root
        .parent()
        .unwrap()
        .join("different-old-checkout");
    let old_root = if cfg!(windows) {
        f.repo.clone() // Exercise the non-verbatim spelling for --previous-root.
    } else {
        canonical_root
    };
    for (file, text) in [
        ("one.md", "First"),
        ("two.md", "Second"),
        ("gone.md", "Gone"),
        ("conflict.md", "Collision"),
        ("redirect.md", "Redirect"),
    ] {
        fs::write(f.repo.join(file), text).unwrap();
        add(&f, file);
    }
    old_key(&f, "one.md", 1);
    old_key(&f, "gone.md", 3);
    old_key(&f, "conflict.md", 4);
    old_key(&f, "redirect.md", 5);
    let other_path = other_root.join("two.md");
    f.db()
        .execute(
            "UPDATE documents SET path = ?1 WHERE id = 2",
            [other_path.to_str()],
        )
        .unwrap();
    f.db().execute(
        "INSERT INTO documents(path,title,content_hash,byte_len) VALUES ('conflict.md','Occupied','old',1)", [],
    ).unwrap();
    move_checkout(&mut f, "present");
    fs::remove_file(f.repo.join("gone.md")).unwrap();
    fs::remove_file(f.repo.join("redirect.md")).unwrap();
    let outside = f.temp.path().join("redirect-target");
    fs::create_dir(&outside).unwrap();
    fs::write(outside.join("redirect.md"), "Redirect").unwrap();
    #[cfg(unix)]
    std::os::unix::fs::symlink(outside.join("redirect.md"), f.repo.join("redirect.md")).unwrap();
    #[cfg(windows)]
    {
        // Junctions need no Developer Mode; exercise a redirected parent.
        let link = f.repo.join("junction");
        assert!(
            f.command("cmd")
                .args(["/C", "mklink", "/J"])
                .arg(&link)
                .arg(&outside)
                .status()
                .unwrap()
                .success()
        );
        let old = old_root.join("junction/redirect.md");
        f.db()
            .execute(
                "UPDATE documents SET path = ?1 WHERE id = 5",
                [old.to_str()],
            )
            .unwrap();
    }
    let ambiguous = f.json(&["doc", "repair-paths", "--json"]);
    assert_eq!(ambiguous["inferred_roots"].as_array().unwrap().len(), 2);
    assert!(ambiguous["confirmation"].is_null());
    assert_eq!(ambiguous["changes"], json!([]));
    let args = [
        "doc",
        "repair-paths",
        "--json",
        "--previous-root",
        old_root.to_str().unwrap(),
    ];
    let preview = f.json(&args);
    assert_eq!(preview["changes"].as_array().unwrap().len(), 1);
    assert_eq!(preview["changes"][0]["id"], 1);
    assert_eq!(
        preview["skipped"]
            .as_array()
            .unwrap()
            .iter()
            .map(|skip| skip["id"].as_i64().unwrap())
            .collect::<Vec<_>>(),
        [3, 4, 5]
    );
    let before = snapshot(&f);
    let confirm = ["--confirm", preview["confirmation"].as_str().unwrap()];
    let result = f.json(&[args.as_slice(), &confirm].concat());
    assert_eq!(result["applied"], true);
    assert_eq!(snapshot(&f), before);
    assert!(f.json(&args)["confirmation"].is_null());
    assert_eq!(
        f.json(&["doc", "show", "2", "--json"])["path"],
        other_path.to_str().unwrap()
    );
}

#[test]
fn doc_relocation_refuses_a_shared_sqlite_sidecar_before_opening_it() {
    let f = Fixture::new();
    let outside = f.temp.path().join("outside-wal");
    fs::write(&outside, b"unrelated bytes").unwrap();
    fs::hard_link(&outside, f.repo.join(".memhub/project.sqlite-wal")).unwrap();
    let report = f.run(&["doc", "repair-paths", "--json"]);
    assert!(!report.status.success());
    assert!(String::from_utf8_lossy(&report.stderr).contains("direct, unshared SQLite sidecars"));
    assert_eq!(fs::read(&outside).unwrap(), b"unrelated bytes");
}

#[test]
fn doc_relocation_relative_lookup_uses_the_callers_directory() {
    let f = Fixture::new();
    let nested = f.repo.join("nested");
    fs::create_dir(&nested).unwrap();
    fs::write(f.repo.join("guide.md"), "# Root\n\nkeep this snapshot").unwrap();
    fs::write(nested.join("guide.md"), "# Not ingested").unwrap();
    let id = add(&f, "guide.md")["id"].to_string();
    let before = snapshot(&f);
    let run = |args: &[&str]| {
        f.command(env!("CARGO_BIN_EXE_memhub"))
            .current_dir(&nested)
            .args(args)
            .output()
            .unwrap()
    };
    for (verb, field) in [("show", "found"), ("rm", "removed")] {
        let result = run(&["doc", verb, "guide.md", "--json"]);
        assert_eq!(result.status.code(), Some(1), "{result:?}");
        let json: Value = serde_json::from_slice(&result.stdout).unwrap();
        assert_eq!(json[field], false);
    }
    for args in [
        &["doc", "archive", "guide.md", "--reason", "not the root"][..],
        &["doc", "unarchive", "guide.md"],
    ] {
        let result = run(args);
        assert!(!result.status.success(), "{args:?}: {result:?}");
        assert!(
            String::from_utf8_lossy(&result.stderr).contains("no document matched"),
            "{args:?}: {result:?}"
        );
    }
    assert_eq!(snapshot(&f), before);
    let shown = run(&["doc", "show", &id, "--json"]);
    assert!(shown.status.success(), "{shown:?}");
    let shown: Value = serde_json::from_slice(&shown.stdout).unwrap();
    assert_eq!(shown, f.json(&["doc", "show", "guide.md", "--json"]));
    let from_parent = run(&["doc", "show", "../guide.md", "--json"]);
    assert!(from_parent.status.success(), "{from_parent:?}");
    assert_eq!(
        serde_json::from_slice::<Value>(&from_parent.stdout).unwrap(),
        shown
    );
}

#[cfg(any(unix, windows))]
#[test]
fn doc_relocation_lookup_never_substitutes_a_redirected_target() {
    let f = Fixture::new();
    let caller = f.repo.join("nested");
    let a = caller.join("a");
    let b = caller.join("b");
    for (dir, text) in [(&a, "# Snapshot A"), (&b, "# Snapshot B")] {
        fs::create_dir_all(dir).unwrap();
        fs::write(dir.join("guide.md"), text).unwrap();
    }
    let id_a = add(&f, "nested/a/guide.md")["id"].as_i64().unwrap();
    let id_b = add(&f, "nested/b/guide.md")["id"].as_i64().unwrap();
    let shown_b = f.json(&["doc", "show", &id_b.to_string(), "--json"]);
    let listed_b = listed(&f, id_b);
    fs::write(f.repo.join("extra.md"), "# A competing stored snapshot").unwrap();
    let extra_id = add(&f, "extra.md")["id"].as_i64().unwrap();
    let original_a = a.join("guide.md").canonicalize().unwrap();
    f.db()
        .execute(
            "UPDATE documents SET path = ?1 WHERE id = ?2",
            params![original_a.to_str(), extra_id],
        )
        .unwrap();
    fs::remove_file(a.join("guide.md")).unwrap();
    fs::remove_dir(&a).unwrap();
    #[cfg(unix)]
    std::os::unix::fs::symlink(&b, &a).unwrap();
    #[cfg(windows)]
    assert!(
        f.command("cmd")
            .args(["/C", "mklink", "/J"])
            .arg(&a)
            .arg(&b)
            .status()
            .unwrap()
            .success()
    );
    let run = |args: &[&str]| {
        f.command(env!("CARGO_BIN_EXE_memhub"))
            .current_dir(&caller)
            .args(args)
            .output()
            .unwrap()
    };
    let source = "a/guide.md";
    let archive = ["doc", "archive", source, "--reason", "retired"];
    let unarchive = ["doc", "unarchive", source];
    let remove = ["doc", "rm", source, "--json"];
    let show = ["doc", "show", source, "--json"];
    let before = snapshot(&f);
    for args in [&archive[..], &unarchive, &remove, &show] {
        let result = run(args);
        assert!(!result.status.success(), "{result:?}");
        assert!(String::from_utf8_lossy(&result.stderr).contains("multiple documents"));
    }
    assert_eq!(snapshot(&f), before);
    f.ok(&["doc", "rm", &extra_id.to_string()]);
    let shown = run(&show);
    assert!(shown.status.success(), "{shown:?}");
    assert_eq!(
        serde_json::from_slice::<Value>(&shown.stdout).unwrap()["id"],
        id_a
    );
    assert!(run(&archive).status.success());
    assert!(listed(&f, id_a)["archived_at"].is_string());
    assert!(run(&unarchive).status.success());
    assert!(listed(&f, id_a)["archived_at"].is_null());
    // The legacy absolute spelling remains usable even at a redirected
    // location, but the redirect alone cannot name B after A is removed.
    f.db()
        .execute(
            "UPDATE documents SET path = ?1 WHERE id = ?2",
            params![original_a.to_str(), id_a],
        )
        .unwrap();
    let absolute_a = if cfg!(windows) {
        a.join("guide.md")
    } else {
        original_a
    };
    let shown = run(&["doc", "show", absolute_a.to_str().unwrap(), "--json"]);
    assert!(shown.status.success(), "{shown:?}");
    assert_eq!(
        serde_json::from_slice::<Value>(&shown.stdout).unwrap()["id"],
        id_a
    );
    assert!(run(&remove).status.success());
    assert_eq!(run(&show).status.code(), Some(1));
    assert_eq!(
        f.json(&["doc", "show", &id_b.to_string(), "--json"]),
        shown_b
    );
    assert_eq!(listed(&f, id_b), listed_b);
}

#[cfg(any(unix, windows))]
#[test]
fn doc_relocation_absolute_lookup_anchors_a_checkout_alias_without_following_internal_links() {
    let f = Fixture::new();
    let alias = f.temp.path().join("alias");
    let local = f.repo.join("named");
    let target = f.repo.join("target");
    for dir in [&local, &target] {
        fs::create_dir(dir).unwrap();
        fs::write(dir.join("guide.md"), "# Stored").unwrap();
    }
    let make_alias = |link: &Path, to: &Path| {
        #[cfg(unix)]
        std::os::unix::fs::symlink(to, link).unwrap();
        #[cfg(windows)]
        assert!(
            f.command("cmd")
                .args(["/C", "mklink", "/J"])
                .arg(link)
                .arg(to)
                .status()
                .unwrap()
                .success()
        );
    };
    make_alias(&alias, &f.repo);
    let named = add(&f, "named/guide.md")["id"].as_i64().unwrap();
    let other = add(&f, "target/guide.md")["id"].as_i64().unwrap();
    let other_key = old_key(&f, "target/guide.md", other);
    f.db()
        .execute(
            "UPDATE projects SET root_path = ?1",
            [alias.to_str().unwrap()],
        )
        .unwrap();
    let aliased = alias.join("named/guide.md");
    let path = aliased.to_str().unwrap();
    assert_eq!(f.json(&["doc", "show", path, "--json"])["id"], named);
    let former: Option<String> = f
        .db()
        .query_row("SELECT former_document_root FROM projects", [], |r| {
            r.get(0)
        })
        .unwrap();
    assert!(former.is_none(), "an alias is not a former checkout");
    fs::remove_file(local.join("guide.md")).unwrap();
    fs::remove_dir(&local).unwrap();
    make_alias(&local, &target);
    assert_eq!(f.json(&["doc", "show", path, "--json"])["id"], named);
    f.ok(&["doc", "rm", path]);
    assert!(!f.run(&["doc", "rm", path]).status.success());
    assert_eq!(listed(&f, other)["path"], other_key.to_str().unwrap());
}

#[test]
fn doc_relocation_does_not_claim_an_unrelated_external_suffix() {
    for file in ["README.md", "docs/guide.md"] {
        let f = Fixture::new();
        let vendor = f.temp.path().join("vendor");
        let external = vendor.join(file);
        fs::create_dir_all(external.parent().unwrap()).unwrap();
        fs::write(&external, "# Vendor snapshot").unwrap();
        let metadata = add(&f, external.to_str().unwrap());
        let id = metadata["id"].as_i64().unwrap();
        fs::remove_dir_all(vendor).unwrap();
        let local = f.repo.join(file);
        fs::create_dir_all(local.parent().unwrap()).unwrap();
        fs::write(local, "# Different project snapshot").unwrap();
        let plan = f.json(&["doc", "repair-paths", "--json"]);
        assert!(plan["confirmation"].is_null());
        let new = add(&f, file);
        assert_eq!(new["status"], "created");
        assert_ne!(new["id"], id);
        assert_eq!(new["path"], file);
        let shown = f.json(&["doc", "show", &id.to_string(), "--json"]);
        assert_eq!(shown["path"], metadata["path"]);
        assert_eq!(shown["chunks"][0]["body"], "# Vendor snapshot");
        assert!(listed(&f, id)["archived_at"].is_null());
        let scan = f.scan();
        f.ok(&action(
            row_item(&scan, "out_of_date_document", id),
            "archive",
        ));
        assert!(listed(&f, id)["archived_at"].is_string());
    }
}

#[test]
fn doc_relocation_explicit_root_cannot_claim_another_credible_destination() {
    let mut f = Fixture::new();
    fs::create_dir(f.repo.join("docs")).unwrap();
    fs::write(f.repo.join("docs/guide.md"), "# Same likely destination").unwrap();
    add(&f, "docs/guide.md");
    let old = old_key(&f, "docs/guide.md", 1);
    let root = old.parent().unwrap().parent().unwrap();
    let other = root.parent().unwrap().join("other/docs/guide.md");
    f.db()
        .execute(
            "INSERT INTO documents(path,title,content_hash,byte_len)
             SELECT ?1,title,content_hash,byte_len FROM documents WHERE id = 1",
            [other.to_str()],
        )
        .unwrap();
    move_checkout(&mut f, "moved");
    let report = f.json(&[
        "doc",
        "repair-paths",
        "--json",
        "--previous-root",
        root.to_str().unwrap(),
    ]);
    assert!(report["confirmation"].is_null());
    assert_eq!(report["changes"], json!([]));
    assert_eq!(
        report["skipped"][0]["reason"],
        "another document claims this checkout path"
    );
}

#[cfg(unix)]
#[test]
fn doc_relocation_unix_legacy_absolute_nonportable_path_can_refresh() {
    let f = Fixture::new();
    let source = "design:v1.md";
    fs::write(f.repo.join(source), "# Original").unwrap();
    let refused = f.run(&["doc", "add", "--", source]);
    assert!(!refused.status.success());
    assert!(String::from_utf8_lossy(&refused.stderr).contains("not portable"));
    fs::write(f.repo.join("portable.md"), "# Original").unwrap();
    let id = add(&f, "portable.md")["id"].as_i64().unwrap();
    let legacy = old_key(&f, source, id);
    fs::write(f.repo.join(source), "# Edited").unwrap();
    let scan = f.scan();
    f.ok(&action(
        row_item(&scan, "out_of_date_document", id),
        "re_ingest",
    ));
    let shown = f.json(&["doc", "show", &id.to_string(), "--json"]);
    assert_eq!(shown["path"], legacy.to_str().unwrap());
    assert_eq!(shown["chunks"][0]["body"], "# Edited");
    assert!(items(&f.scan()).is_empty());
}

#[cfg(unix)]
#[test]
fn doc_relocation_unix_non_utf8_parent_does_not_require_an_absolute_key() {
    use std::ffi::OsStr;
    use std::os::unix::ffi::OsStrExt;

    let mut f = Fixture::new();
    let parent = f.temp.path().join(OsStr::from_bytes(b"parent-\xff"));
    match fs::create_dir(&parent) {
        // The fixture volume on macOS may require UTF-8 names itself.
        Err(err)
            if cfg!(target_os = "macos")
                && matches!(err.raw_os_error(), Some(libc::EILSEQ | libc::EINVAL)) =>
        {
            eprintln!("fixture filesystem does not support non-UTF-8 filenames: {err}");
            return;
        }
        result => result.unwrap(),
    }
    let repo = parent.join("checkout");
    fs::rename(&f.repo, &repo).unwrap();
    f.repo = repo;
    fs::write(f.repo.join("guide.md"), "# Portable text").unwrap();
    let added = add(&f, "guide.md");
    assert_eq!(added["path"], "guide.md");
    assert_eq!(
        f.json(&["doc", "show", "guide.md", "--json"])["id"],
        added["id"]
    );
    assert_eq!(add(&f, "guide.md")["status"], "unchanged");
    assert_eq!(
        document_sources(&f)["message"],
        "1 checkout-relative, 0 absolute; 0 unavailable (0 possible relocations)"
    );
    assert!(items(&f.scan()).is_empty());
    f.ok(&["doc", "rm", "guide.md"]);

    let lossy_key = f.temp.path().join("name-\u{fffd}.md");
    fs::write(&lossy_key, "# Different valid path").unwrap();
    add(&f, lossy_key.to_str().unwrap());
    let before = snapshot(&f);
    for raw in [b"name-\xff.md", b"name-\xfe.md"] {
        let external = f.temp.path().join(OsStr::from_bytes(raw));
        fs::write(&external, "# Must not refresh lossy key").unwrap();
        let out = f
            .command(env!("CARGO_BIN_EXE_memhub"))
            .args(["doc", "add", "--"])
            .arg(&external)
            .output()
            .unwrap();
        assert!(!out.status.success(), "{out:?}");
        assert!(String::from_utf8_lossy(&out.stderr).contains("requires a UTF-8 path"));
    }
    assert_eq!(snapshot(&f), before);
}

#[cfg(unix)]
#[test]
fn doc_relocation_human_preview_escapes_path_boundaries() {
    let mut f = Fixture::new();
    let key = "line\nbreak\u{1b}.md";
    fs::write(f.repo.join(key), "# Snapshot").unwrap();
    let id = add(&f, key)["id"].as_i64().unwrap();
    let old = old_key(&f, key, id);
    move_checkout(&mut f, "moved\ncheckout");
    let output = String::from_utf8(f.ok(&["doc", "repair-paths"])).unwrap();
    let checkout = f.repo.canonicalize().unwrap();
    assert!(
        output
            .lines()
            .any(|line| line == format!("Checkout: {checkout:?}"))
    );
    assert!(
        output
            .lines()
            .any(|line| line == format!("  #{id}: {old:?} -> {key:?}"))
    );
    assert!(!output.contains('\u{1b}'));
    let json = f.json(&["doc", "repair-paths", "--json"]);
    assert_eq!(json["changes"][0]["to"], key);
    assert_eq!(json["changes"][0]["from"], old.to_str().unwrap());
}
