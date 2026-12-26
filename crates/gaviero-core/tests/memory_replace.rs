//! Replaceable memories: a flag's `supersedes` refs retire the memories it
//! corrects, dedup ignores retired rows, and `/consolidate rollback` undoes a
//! replacement in whichever store it landed.
//!
//! Harness style: `tests/multi_db_memory.rs`.

use std::path::PathBuf;
use std::sync::Arc;

use anyhow::Result;
use tempfile::TempDir;

use gaviero_core::memory::{
    DeletedBy, Embedder, MemoryKind, MemorySource, MemoryStore, MemoryStores, StoreResult, WriteMeta,
    WriteScope,
};
use gaviero_core::workspace::Workspace;

// ── Test helpers ────────────────────────────────────────────────────

/// Deterministic 8-dim embedder (as in `multi_db_memory.rs`).
struct TestEmbedder;

#[async_trait::async_trait]
impl Embedder for TestEmbedder {
    fn name(&self) -> &str {
        "mock"
    }

    fn dimension(&self) -> usize {
        8
    }

    async fn embed(
        &self,
        text: &str,
        _purpose: gaviero_core::memory::EmbeddingPurpose,
    ) -> Result<Vec<f32>> {
        let mut v = vec![0.0f32; 8];
        for (i, b) in text.bytes().enumerate() {
            v[i % 8] += b as f32;
        }
        let norm = v.iter().map(|x| x * x).sum::<f32>().sqrt();
        if norm > 0.0 {
            for x in &mut v {
                *x /= norm;
            }
        }
        Ok(v)
    }
}

/// Every text gets the same vector: cosine 1.0 between any two texts, so
/// only the lexical check separates them.
struct FixedEmbedder;

#[async_trait::async_trait]
impl Embedder for FixedEmbedder {
    fn name(&self) -> &str {
        "mock"
    }

    fn dimension(&self) -> usize {
        8
    }

    async fn embed(
        &self,
        _text: &str,
        _purpose: gaviero_core::memory::EmbeddingPurpose,
    ) -> Result<Vec<f32>> {
        let mut v = vec![0.0f32; 8];
        v[0] = 1.0;
        Ok(v)
    }
}

fn embedder() -> Arc<dyn Embedder> {
    Arc::new(TestEmbedder) as Arc<dyn Embedder>
}

fn open_registry(
    workspace_root: &std::path::Path,
    workspace: &Workspace,
    global_dir: &std::path::Path,
) -> Arc<MemoryStores> {
    MemoryStores::open_with_paths(
        workspace_root,
        workspace,
        embedder(),
        "mock".to_string(),
        &global_dir.join("global.db"),
    )
    .expect("open registry")
}

fn annotated() -> WriteMeta {
    WriteMeta::for_source(MemorySource::LlmAnnotated).with_importance(0.7)
}

fn superseded_by(store: &MemoryStore, id: i64) -> Option<i64> {
    let db: PathBuf = store.db_path().expect("file-backed store").to_path_buf();
    let conn = rusqlite::Connection::open(db).unwrap();
    conn.query_row(
        "SELECT superseded_by FROM memories WHERE id = ?1",
        rusqlite::params![id],
        |r| r.get(0),
    )
    .unwrap()
}

fn inserted(res: StoreResult) -> i64 {
    match res {
        StoreResult::Inserted(id) => id,
        other => panic!("expected Inserted, got {other:?}"),
    }
}

// ── Step 3.1: dedup ignores retired rows ────────────────────────────

#[tokio::test]
async fn restating_a_retired_fact_brings_it_back() {
    let dir = TempDir::new().unwrap();
    let store = MemoryStore::open(&dir.path().join("m.db"), embedder()).unwrap();
    let scope = WriteScope::Workspace;
    let old = inserted(
        store
            .store_scoped(&scope, "builds run with the release profile", &annotated())
            .await
            .unwrap(),
    );
    let new = inserted(
        store
            .store_scoped(&scope, "builds use the dev profile by default", &annotated())
            .await
            .unwrap(),
    );
    store.supersede_memory(old, new).await.unwrap();
    assert_eq!(superseded_by(&store, old), Some(new));

    let res = store
        .store_scoped(&scope, "builds run with the release profile", &annotated())
        .await
        .unwrap();
    assert!(matches!(res, StoreResult::Deduplicated(id) if id == old), "{res:?}");
    assert_eq!(superseded_by(&store, old), None, "the restated fact is back in play");
}

/// A store where every text has the same vector: only words, type, kind,
/// scope and author keep memories apart.
fn same_vector_store(dir: &TempDir) -> MemoryStore {
    MemoryStore::open(
        &dir.path().join("m.db"),
        Arc::new(FixedEmbedder) as Arc<dyn Embedder>,
    )
    .unwrap()
}

const TREE: &str = "the parser keeps token spans for every node in the tree";
const FOREST: &str = "the parser keeps token spans for every node in the forest";

#[tokio::test]
async fn a_near_identical_correction_replaces_the_old_text() {
    let dir = TempDir::new().unwrap();
    let store = same_vector_store(&dir);
    let scope = WriteScope::Workspace;
    let old = inserted(store.store_scoped(&scope, TREE, &annotated()).await.unwrap());

    let new = inserted(store.store_scoped(&scope, FOREST, &annotated()).await.unwrap());
    assert_eq!(superseded_by(&store, old), Some(new));
    assert_eq!(superseded_by(&store, new), None);

    // Rows the caller replaces itself are left to it.
    let third = "the parser keeps token spans for every node in the wood";
    let third = inserted(
        store
            .store_scoped_replacing(&scope, third, &annotated(), &[new])
            .await
            .unwrap(),
    );
    assert_ne!(third, new);
    assert_eq!(superseded_by(&store, new), None);
}

#[tokio::test]
async fn another_full_stop_or_line_break_is_the_same_text() {
    let dir = TempDir::new().unwrap();
    let store = same_vector_store(&dir);
    let scope = WriteScope::Workspace;
    let old = inserted(store.store_scoped(&scope, TREE, &annotated()).await.unwrap());
    let same = format!("{}.\n", TREE.replace(" for ", "\n for "));
    let res = store.store_scoped(&scope, &same, &annotated()).await.unwrap();
    assert!(matches!(res, StoreResult::Deduplicated(id) if id == old), "{res:?}");

    // One changed key is another text, although its words are the same.
    let keys = ["the panel opens with Alt+, from any tab", "the panel opens with Alt+- from any tab"];
    let comma = inserted(store.store_scoped(&scope, keys[0], &annotated()).await.unwrap());
    let minus = inserted(store.store_scoped(&scope, keys[1], &annotated()).await.unwrap());
    assert_eq!(superseded_by(&store, comma), Some(minus));
}

#[tokio::test]
async fn an_agent_never_replaces_a_user_memory_but_the_user_replaces_both() {
    let dir = TempDir::new().unwrap();
    let store = same_vector_store(&dir);
    let scope = WriteScope::Workspace;
    let user = WriteMeta::user_remember();
    let old = inserted(store.store_scoped(&scope, TREE, &user).await.unwrap());

    let res = store.store_scoped(&scope, FOREST, &annotated()).await.unwrap();
    assert!(matches!(res, StoreResult::Deduplicated(id) if id == old), "{res:?}");
    assert_eq!(superseded_by(&store, old), None);

    let new = inserted(store.store_scoped(&scope, FOREST, &user).await.unwrap());
    assert_eq!(superseded_by(&store, old), Some(new));

    let agent_gotcha = annotated().with_type(MemoryType::Gotcha);
    let gotcha = inserted(store.store_scoped(&scope, TREE_GOTCHA, &agent_gotcha).await.unwrap());
    let fixed = TREE_GOTCHA.replace("panics", "stops");
    let by_user = user.clone().with_type(MemoryType::Gotcha);
    let fixed = inserted(store.store_scoped(&scope, &fixed, &by_user).await.unwrap());
    assert_eq!(superseded_by(&store, gotcha), Some(fixed));
}

const TREE_GOTCHA: &str = "the parser panics when a node in the tree has no token span";

#[tokio::test]
async fn type_kind_and_scope_keep_near_duplicates_apart() {
    let dir = TempDir::new().unwrap();
    let store = same_vector_store(&dir);
    let repo = WriteScope::Repo {
        repo_id: "r".into(),
    };
    let module = WriteScope::Module {
        repo_id: "r".into(),
        module_path: "parser".into(),
    };
    let decision = annotated().with_type(MemoryType::Decision);
    let old = inserted(store.store_scoped(&repo, TREE, &decision).await.unwrap());

    let gotcha = annotated().with_type(MemoryType::Gotcha);
    inserted(store.store_scoped(&repo, FOREST, &gotcha).await.unwrap());
    let summary = decision.clone().with_kind(MemoryKind::Summary);
    let grove = TREE.replace("tree", "grove");
    inserted(store.store_scoped(&repo, &grove, &summary).await.unwrap());
    // A different text in a narrower scope is kept, and hides nothing.
    let wood = TREE.replace("tree", "wood");
    let narrow = inserted(store.store_scoped(&module, &wood, &decision).await.unwrap());
    assert_eq!(superseded_by(&store, old), None);
    assert_eq!(superseded_by(&store, narrow), None);

    // The user's word at the broader scope covers what an agent says below it.
    let user = WriteMeta::user_remember().with_type(MemoryType::Convention);
    let said = "keep token spans for every node in the graph";
    inserted(store.store_scoped(&repo, said, &user).await.unwrap());
    let agent = annotated().with_type(MemoryType::Convention);
    let below = said.replace("graph", "table");
    let res = store.store_scoped(&module, &below, &agent).await.unwrap();
    assert!(matches!(res, StoreResult::AlreadyCovered), "{res:?}");
}

#[tokio::test]
async fn restating_a_replaced_text_makes_it_the_newest_again() {
    let dir = TempDir::new().unwrap();
    let store = same_vector_store(&dir);
    let scope = WriteScope::Workspace;
    let old = inserted(store.store_scoped(&scope, TREE, &annotated()).await.unwrap());
    let new = inserted(store.store_scoped(&scope, FOREST, &annotated()).await.unwrap());
    for id in [old, new] {
        set_created_at(&store, id, "2026-01-02 03:04:05");
    }

    let res = store.store_scoped(&scope, TREE, &annotated()).await.unwrap();
    assert!(matches!(res, StoreResult::Deduplicated(id) if id == old), "{res:?}");
    assert_eq!(superseded_by(&store, old), None);
    assert_eq!(superseded_by(&store, new), Some(old));
    let shown = store.search_at_level(&ScopeFilter::Workspace, TREE, 10).await.unwrap();
    assert_eq!(shown.len(), 1);
    assert!(shown[0].created_at.as_str() > "2026-01-02 03:04:05", "{}", shown[0].created_at);
}

/// `superseded_by` is a foreign key: deleting the newer memory must work, and
/// must not bring the outdated one back.
#[tokio::test]
async fn deleting_a_replacement_keeps_the_old_text_retired() {
    let dir = TempDir::new().unwrap();
    let store = same_vector_store(&dir);
    let scope = WriteScope::Workspace;
    let old = inserted(store.store_scoped(&scope, TREE, &annotated()).await.unwrap());
    let new = inserted(store.store_scoped(&scope, FOREST, &annotated()).await.unwrap());

    let audit = store
        .soft_delete_memory(new, DeletedBy::UserCommand, None, None)
        .await
        .expect("a replacement can be deleted");
    assert!(store.search_at_level(&ScopeFilter::Workspace, TREE, 10).await.unwrap().is_empty());

    // Undoing the deletion brings back the replacement only.
    store.restore_deletion(audit).await.unwrap();
    let shown = store.search_at_level(&ScopeFilter::Workspace, TREE, 10).await.unwrap();
    assert_eq!(shown.iter().map(|m| m.content.as_str()).collect::<Vec<_>>(), [FOREST]);

    // The retired row can be deleted too.
    store.soft_delete_memory(old, DeletedBy::UserCommand, None, None).await.unwrap();
}

fn set_created_at(store: &MemoryStore, id: i64, at: &str) {
    let db: PathBuf = store.db_path().expect("file-backed store").to_path_buf();
    rusqlite::Connection::open(db)
        .unwrap()
        .execute("UPDATE memories SET created_at = ?1 WHERE id = ?2", rusqlite::params![at, id])
        .unwrap();
}

// ── Step 3.4: the writer retires replaced memories ──────────────────

use gaviero_core::memory::{
    MemoryType, ScopeFilter, StoreKind, WriterConfig, WriterHandle, WriterMessage,
    repo_id_for_folder, spawn_writer_task,
};

fn short_ref(text: &str) -> String {
    gaviero_core::memory::schema::content_hash(text)[..8].to_string()
}

fn flag_json(scope: &str, text: &str, supersedes: &[&str]) -> serde_json::Value {
    serde_json::json!({
        "v": 1,
        "flags": [{
            "type": "decision", "importance": 0.8, "scope": scope, "text": text,
            "refs": [], "supersedes": supersedes
        }],
        "session_thread": "replacing a memory",
        "open_questions": []
    })
}

fn writer_for(stores: &Arc<MemoryStores>) -> WriterHandle {
    spawn_writer_task(WriterConfig {
        stores: stores.clone(),
        llm: None,
        observer: None,
        manifest_observer: None,
    })
}

async fn turn(writer: &WriterHandle, turn_id: &str, repo_id: &str, annotations: serde_json::Value) {
    writer
        .enqueue(WriterMessage::TurnComplete {
            session_id: "session-1".into(),
            turn_id: turn_id.into(),
            repo_id: repo_id.into(),
            module_path: None,
            run_id: "run-1".into(),
            transcript: "user: fix it\nassistant: fixed.".into(),
            annotations: Some(annotations),
        })
        .unwrap();
    writer.flush().await.unwrap();
}

/// One single-folder project with its writer and repo id.
struct Project {
    _global: TempDir,
    _root: TempDir,
    stores: Arc<MemoryStores>,
    writer: WriterHandle,
    repo_id: String,
}

fn project() -> Project {
    let global = TempDir::new().unwrap();
    let root = TempDir::new().unwrap();
    let ws = Workspace::single_folder(root.path().to_path_buf());
    let stores = open_registry(root.path(), &ws, global.path());
    let writer = writer_for(&stores);
    let repo_id = repo_id_for_folder(root.path());
    Project {
        _global: global,
        _root: root,
        stores,
        writer,
        repo_id,
    }
}

async fn store_at(p: &Project, scope: &WriteScope, text: &str, meta: &WriteMeta) -> i64 {
    inserted(p.stores.store_scoped(scope, text, meta).await.unwrap())
}

/// Search hides superseded rows.
async fn visible(store: &MemoryStore, level: &ScopeFilter, query: &str) -> Vec<String> {
    store
        .search_at_level(level, query, 50)
        .await
        .unwrap()
        .into_iter()
        .map(|m| m.content)
        .collect()
}

fn id_of(store: &MemoryStore, text: &str) -> i64 {
    let db = store.db_path().unwrap().to_path_buf();
    let conn = rusqlite::Connection::open(db).unwrap();
    conn.query_row(
        "SELECT id FROM memories WHERE content = ?1",
        rusqlite::params![text],
        |r| r.get(0),
    )
    .unwrap()
}

const OLD: &str = "integration tests run with the release profile";
const NEW: &str = "integration tests run with the dev profile since the switch";
/// Close enough to `NEW` to be replaced by it.
const NEARLY_NEW: &str = "integration tests run with the release profile since the switch";

#[tokio::test]
async fn flag_with_ref_retires_the_old_memory() {
    let p = project();
    let repo = WriteScope::Repo {
        repo_id: p.repo_id.clone(),
    };
    let old = store_at(&p, &repo, OLD, &annotated().with_type(MemoryType::Decision)).await;

    turn(&p.writer, "turn-1", &p.repo_id, flag_json("repo", NEW, &[&short_ref(OLD)])).await;

    let store = p.stores.workspace();
    let new = id_of(store, NEW);
    assert_eq!(superseded_by(store, old), Some(new));
    let level = ScopeFilter::Repo {
        repo_id: p.repo_id.clone(),
    };
    let found = visible(store, &level, "integration tests profile").await;
    assert!(found.iter().any(|c| c == NEW), "{found:?}");
    assert!(found.iter().all(|c| c != OLD), "the old memory is hidden: {found:?}");
}

#[tokio::test]
async fn user_memory_is_never_replaced() {
    let p = project();
    let repo = WriteScope::Repo {
        repo_id: p.repo_id.clone(),
    };
    let remembered = "user rule: never push to main without review";
    let paneled = "user note: the staging server is called kestrel";
    let a = store_at(&p, &repo, remembered, &WriteMeta::for_source(MemorySource::UserRemember)).await;
    let b = store_at(&p, &repo, paneled, &WriteMeta::for_source(MemorySource::UserPanel)).await;
    for (store, text) in [(p.stores.workspace(), remembered), (p.stores.workspace(), paneled)] {
        assert!(store.find_by_ref(&short_ref(text)).await.unwrap().is_empty());
    }

    turn(
        &p.writer,
        "turn-1",
        &p.repo_id,
        flag_json(
            "repo",
            "pushing to main is fine for typo fixes",
            &[&short_ref(remembered), &short_ref(paneled)],
        ),
    )
    .await;

    let store = p.stores.workspace();
    assert_eq!(superseded_by(store, a), None);
    assert_eq!(superseded_by(store, b), None);
    // Nothing resolved, so the flag was stored as a plain new memory.
    id_of(store, "pushing to main is fine for typo fixes");
}

#[tokio::test]
async fn unknown_ref_stores_normally() {
    let p = project();
    turn(
        &p.writer,
        "turn-1",
        &p.repo_id,
        flag_json("repo", NEW, &["0f0f0f0f", "not-a-ref", "ABCDEF12"]),
    )
    .await;
    let store = p.stores.workspace();
    let new = id_of(store, NEW);
    assert_eq!(superseded_by(store, new), None);
    let runs = p.stores.workspace().recent_consolidation_runs(10).await.unwrap();
    assert!(runs.is_empty(), "no replacement, no audit: {runs:?}");
}

#[tokio::test]
async fn replacement_takes_the_old_scope() {
    let p = project();
    let old = store_at(&p, &WriteScope::Workspace, OLD, &annotated()).await;

    turn(&p.writer, "turn-1", &p.repo_id, flag_json("repo", NEW, &[&short_ref(OLD)])).await;

    let store = p.stores.get(&StoreKind::Workspace).await.unwrap();
    let new = id_of(&store, NEW);
    assert_eq!(superseded_by(&store, old), Some(new));
    let row = store.get_memory_row(new).await.unwrap().unwrap();
    assert_eq!(
        row.scope_level,
        gaviero_core::memory::scope::SCOPE_WORKSPACE,
        "the new fact takes the replaced memory's scope, not the flag's"
    );
}

// ── Step 3.5: undo and history across stores ───────────────────────

const OTHER_OLD: &str = "the cache directory lives under target/cache";

#[tokio::test]
async fn rollback_restores_and_removes_the_replacement() {
    let p = project();
    let repo = WriteScope::Repo {
        repo_id: p.repo_id.clone(),
    };
    let old_a = store_at(&p, &repo, OLD, &annotated()).await;
    let old_b = store_at(&p, &repo, OTHER_OLD, &annotated()).await;

    turn(
        &p.writer,
        "turn-1",
        &p.repo_id,
        flag_json("repo", NEW, &[&short_ref(OLD), &short_ref(OTHER_OLD)]),
    )
    .await;
    let store = p.stores.workspace();
    let new = id_of(store, NEW);
    assert_eq!(superseded_by(store, old_a), Some(new));
    assert_eq!(superseded_by(store, old_b), Some(new));

    let outcome = p.writer.consolidation_rollback("replace-turn-1").await.unwrap();
    assert_eq!(outcome.reversed, 2, "{outcome:?}");
    assert!(outcome.failed.is_empty(), "{outcome:?}");
    assert_eq!(superseded_by(store, old_a), None);
    assert_eq!(superseded_by(store, old_b), None);
    assert!(
        store.get_memory_row(new).await.unwrap().is_none(),
        "the replacement is removed"
    );
}

/// A flag that names one old memory also replaces a near-duplicate it did not
/// name; the rollback brings both back.
#[tokio::test]
async fn rollback_restores_what_the_write_replaced_by_itself() {
    let p = project();
    let repo = WriteScope::Repo {
        repo_id: p.repo_id.clone(),
    };
    let decision = annotated().with_type(MemoryType::Decision);
    let named = store_at(&p, &repo, OTHER_OLD, &decision).await;
    let unnamed = store_at(&p, &repo, NEARLY_NEW, &decision).await;

    turn(&p.writer, "turn-1", &p.repo_id, flag_json("repo", NEW, &[&short_ref(OTHER_OLD)])).await;
    let store = p.stores.workspace();
    let new = id_of(store, NEW);
    assert_eq!(superseded_by(store, named), Some(new));
    assert_eq!(superseded_by(store, unnamed), Some(new));

    let outcome = p.writer.consolidation_rollback("replace-turn-1").await.unwrap();
    assert!(outcome.failed.is_empty(), "{outcome:?}");
    assert_eq!(superseded_by(store, named), None);
    assert_eq!(superseded_by(store, unnamed), None);
    assert!(store.get_memory_row(new).await.unwrap().is_none());
}

#[tokio::test]
async fn rollback_keeps_a_deduplicated_replacement() {
    let p = project();
    let repo = WriteScope::Repo {
        repo_id: p.repo_id.clone(),
    };
    let old = store_at(&p, &repo, OLD, &annotated()).await;
    // The corrected fact is already stored word for word.
    let existing = store_at(&p, &repo, NEW, &annotated()).await;

    turn(&p.writer, "turn-1", &p.repo_id, flag_json("repo", NEW, &[&short_ref(OLD)])).await;
    let store = p.stores.workspace();
    assert_eq!(superseded_by(store, old), Some(existing));

    let outcome = p.writer.consolidation_rollback("replace-turn-1").await.unwrap();
    assert_eq!(outcome.reversed, 1, "{outcome:?}");
    assert_eq!(superseded_by(store, old), None);
    assert!(
        store.get_memory_row(existing).await.unwrap().is_some(),
        "a row that existed before the turn is never deleted"
    );
}

/// A workspace whose second folder ("library") has its own memory DB.
struct TwoFolders {
    _global: TempDir,
    _root: TempDir,
    _lib: TempDir,
    stores: Arc<MemoryStores>,
    writer: WriterHandle,
    root_id: String,
    lib_id: String,
}

fn two_folders() -> TwoFolders {
    let global = TempDir::new().unwrap();
    let root = TempDir::new().unwrap();
    let lib = TempDir::new().unwrap();
    let mut ws = Workspace::single_folder(root.path().to_path_buf());
    ws.add_root(lib.path().to_path_buf(), Some("library".into()));
    let stores = open_registry(root.path(), &ws, global.path());
    let writer = writer_for(&stores);
    TwoFolders {
        root_id: repo_id_for_folder(root.path()),
        lib_id: repo_id_for_folder(lib.path()),
        _global: global,
        _root: root,
        _lib: lib,
        stores,
        writer,
    }
}

#[tokio::test]
async fn rollback_reaches_folder_stores() {
    let t = two_folders();
    let lib_scope = WriteScope::Repo {
        repo_id: t.lib_id.clone(),
    };
    let old = inserted(t.stores.store_scoped(&lib_scope, OLD, &annotated()).await.unwrap());
    let lib_store = t
        .stores
        .get(&StoreKind::Folder {
            repo_id: t.lib_id.clone(),
        })
        .await
        .unwrap();
    assert!(!Arc::ptr_eq(&lib_store, t.stores.workspace()));

    turn(&t.writer, "turn-1", &t.lib_id, flag_json("repo", NEW, &[&short_ref(OLD)])).await;
    let new = id_of(&lib_store, NEW);
    assert_eq!(superseded_by(&lib_store, old), Some(new));
    assert!(
        t.stores
            .workspace()
            .consolidation_audit_for_batch("replace-turn-1")
            .await
            .unwrap()
            .is_empty(),
        "the audit lives with the retired memory"
    );

    let outcome = t.writer.consolidation_rollback("replace-turn-1").await.unwrap();
    assert_eq!(outcome.reversed, 1, "{outcome:?}");
    assert_eq!(superseded_by(&lib_store, old), None);
    assert!(lib_store.get_memory_row(new).await.unwrap().is_none());
}

#[tokio::test]
async fn history_lists_runs_from_every_store() {
    let t = two_folders();
    t.stores
        .store_scoped(&WriteScope::Workspace, OLD, &annotated())
        .await
        .unwrap();
    t.stores
        .store_scoped(
            &WriteScope::Repo {
                repo_id: t.lib_id.clone(),
            },
            OTHER_OLD,
            &annotated(),
        )
        .await
        .unwrap();

    turn(&t.writer, "turn-1", &t.root_id, flag_json("repo", NEW, &[&short_ref(OLD)])).await;
    turn(
        &t.writer,
        "turn-2",
        &t.lib_id,
        flag_json("repo", "the cache directory moved to .cache", &[&short_ref(OTHER_OLD)]),
    )
    .await;

    let runs = t.stores.recent_consolidation_runs(10).await.unwrap();
    let ids: Vec<&str> = runs.iter().map(|r| r.batch_id.as_str()).collect();
    assert!(ids.contains(&"replace-turn-1"), "{ids:?}");
    assert!(ids.contains(&"replace-turn-2"), "{ids:?}");
    for r in &runs {
        assert_eq!((r.ops, r.applied), (1, 1), "{r:?}");
        assert!(!r.rolled_back);
    }
    // The workspace store alone only knows its own run.
    let local = t.stores.workspace().recent_consolidation_runs(10).await.unwrap();
    assert_eq!(local.len(), 1, "{local:?}");
}
