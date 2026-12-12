use super::*;

const CACHED: &[&str] = &["prune", "scan", "--for-wrap-up", "--json", "--cache"];
const FRESH: &[&str] = &["prune", "scan", "--for-wrap-up", "--json"];

fn with_similar_facts() -> Fixture {
    let f = Fixture::new();
    let path = f.repo.join(".memhub/config.toml");
    let mut cfg = memhub::config::ProjectConfig::load(&path).unwrap();
    cfg.retrieval.use_reranker = true;
    cfg.save(&path).unwrap();
    let db = f.db();
    for key in ["database", "datastore", "storage"] {
        db.execute(
            "INSERT INTO facts(key,value,verified_at) VALUES
             (?1,'We will run a Postgres server to hold project memory.',CURRENT_TIMESTAMP)",
            [key],
        )
        .unwrap();
    }
    f
}

#[test]
fn cached_review_keeps_evidence_order_and_tracks_edits_and_dismissals() {
    let f = with_similar_facts();
    let path = f.repo.join(".memhub/prune-scores.cache");
    let prior = memhub::commands::sync::LogicalVersion::read(&f.db()).unwrap();
    assert!(
        !f.run(&["prune", "scan", "--cache", "--json"])
            .status
            .success()
    );
    let fresh = f.json(FRESH);
    assert!(!path.exists());
    assert_eq!(f.json(CACHED), fresh);
    let bytes = fs::read(&path).unwrap();
    assert!(!String::from_utf8_lossy(&bytes).contains("Postgres"));
    assert_eq!(f.json(CACHED), fresh);
    assert_eq!(fs::read(&path).unwrap(), bytes);
    assert_eq!(
        memhub::commands::sync::LogicalVersion::read(&f.db()).unwrap(),
        prior
    );

    let id = items(&fresh["prune_wrap_up"])[0]["id"].as_str().unwrap();
    f.ok(&["prune", "dismiss", id]);
    let dismissed = f.json(CACHED);
    assert_eq!(dismissed, f.json(FRESH));
    assert!(
        !items(&dismissed["prune_wrap_up"])
            .iter()
            .any(|i| i["id"] == id)
    );

    f.db()
        .execute(
            "UPDATE facts SET value = 'Cats sleep on a sunny windowsill.' WHERE id = 2",
            [],
        )
        .unwrap();
    let edited = f.json(CACHED);
    assert_ne!(edited, dismissed);
    assert_eq!(edited, f.json(FRESH));
    assert_ne!(fs::read(&path).unwrap(), bytes);
}

#[test]
fn invalid_cache_cannot_hide_findings_or_overwrite_an_unrelated_file() {
    let f = with_similar_facts();
    let path = f.repo.join(".memhub/prune-scores.cache");
    let fresh = f.json(FRESH);
    assert_eq!(f.json(CACHED), fresh);
    let mut bytes = fs::read(&path).unwrap();
    bytes.pop();
    fs::write(&path, bytes).unwrap();
    assert_eq!(f.json(CACHED), fresh);
    fs::write(&path, b"unrelated").unwrap();
    assert_eq!(f.json(CACHED), fresh);
    assert_eq!(fs::read(&path).unwrap(), b"unrelated");
}
