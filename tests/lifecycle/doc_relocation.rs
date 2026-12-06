use super::*;

fn add(f: &Fixture, path: &str) -> Value {
    f.json(&["doc", "add", "--json", "--", path])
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
    fs::write(
        f.repo.join("guides/edited.md"),
        "# Original\n\nvelvetplatypus",
    )
    .unwrap();
    let external = f.temp.path().join("outside.md");
    fs::write(&external, "# External\n\nouter evidence").unwrap();
    let steady = add(&f, "guides/steady.md");
    let edited = add(&f, "guides/edited.md");
    let outside = add(&f, external.to_str().unwrap());
    assert_eq!(steady["path"], "guides/steady.md");
    assert_eq!(edited["path"], "guides/edited.md");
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
    let old_edited = old_key(&f, "guides/edited.md", edited_id);
    let again = add(&f, "guides/steady.md");
    assert_eq!(again["id"], steady_id);
    assert_eq!(again["status"], "unchanged");
    assert_eq!(again["path"], old_steady.to_str().unwrap());
    let before = snapshot(&f);

    move_checkout(&mut f, "moved");
    fs::write(f.repo.join("guides/edited.md"), "# Edited\n\ncopperotter").unwrap();
    let check = document_sources(&f);
    assert_eq!(check["status"], "warn");
    assert_eq!(
        check["message"],
        "0 checkout-relative, 3 absolute; 2 unavailable (2 possible relocations)"
    );
    let scan = f.scan();
    for (id, file) in [
        (steady_id, "guides/steady.md"),
        (edited_id, "guides/edited.md"),
    ] {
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
    assert_eq!(plan["changes"][1]["to"], "guides/edited.md");
    assert_eq!(plan["changes"][1]["file_changed"], true);
    assert_eq!(plan["applied"], false);
    assert_eq!(f.json(&["doc", "ls", "--json"]), list_before);

    fs::write(
        f.repo.join("guides/edited.md"),
        "# Edited again\n\ncopperotter",
    )
    .unwrap();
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
    let shown = f.json(&["doc", "show", "guides/edited.md", "--json"]);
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
    let moved_path = f.repo.join("guides/edited.md");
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
    let refreshed = f.json(&["doc", "show", "guides/edited.md", "--json"]);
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
fn doc_relocation_explicit_root_leaves_ambiguous_missing_conflicting_and_redirected_paths() {
    let mut f = Fixture::new();
    let other_root = f.temp.path().join("different-old-checkout");
    let old_root = f.repo.clone(); // Non-verbatim form on Windows.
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
