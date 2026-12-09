//! End-to-end multi-DB integration tests for the [`MemoryStores`] registry.
//!
//! Exercises the killer use case: a library repo opened from multiple
//! workspaces shares the same per-repo memory DB, while each workspace
//! keeps its own cross-cutting workspace DB. Also covers cross-DB
//! content-hash dedup and the workspace == folder aliasing path.

use std::path::PathBuf;
use std::sync::Arc;

use anyhow::Result;
use tempfile::TempDir;

use gaviero_core::memory::{
    Embedder, MemorySource, MemoryStores, ScopeFilter, StoreKind, StoreResult, WriteMeta,
    WriteScope, WriterConfig, WriterMessage, hash_path, spawn_writer_task,
};
use gaviero_core::workspace::Workspace;

// ── Test helpers ────────────────────────────────────────────────────

/// Deterministic 8-dim embedder. Same texts → same vectors → fixed
/// cosine. Avoids ONNX model loading for fast tests.
struct TestEmbedder {
    model: &'static str,
}

impl TestEmbedder {
    const fn with_model(model: &'static str) -> Self {
        Self { model }
    }
}

#[async_trait::async_trait]
impl Embedder for TestEmbedder {
    fn name(&self) -> &str {
        self.model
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

fn embedder() -> Arc<dyn Embedder> {
    Arc::new(TestEmbedder::with_model("mock")) as Arc<dyn Embedder>
}

fn embedder_named(name: &'static str) -> Arc<dyn Embedder> {
    Arc::new(TestEmbedder::with_model(name)) as Arc<dyn Embedder>
}

/// Build a Workspace whose only folder is the workspace_root itself
/// (single-folder open — workspace + folder DBs alias).
fn single_folder_workspace(root: PathBuf) -> Workspace {
    Workspace::single_folder(root)
}

/// Build a Workspace with a distinct workspace root and one extra
/// folder (the "library repo" use case).
fn workspace_with_library(workspace_root: PathBuf, library_root: PathBuf) -> Workspace {
    let mut ws = Workspace::single_folder(workspace_root);
    ws.add_root(library_root, Some("library".into()));
    ws
}

/// One `<turn_annotations>` flag, already shaped as the JSON envelope the
/// chat path hands to `WriterMessage::TurnComplete`.
fn annotations_with_flag(scope: &str, text: &str) -> serde_json::Value {
    serde_json::json!({
        "v": 1,
        "flags": [
            { "type": "decision", "importance": 0.8, "scope": scope, "text": text, "refs": [] }
        ],
        "session_thread": "scope-routing regression",
        "open_questions": []
    })
}

fn open_registry(
    workspace_root: &std::path::Path,
    workspace: &Workspace,
    global_dir: &std::path::Path,
) -> Arc<MemoryStores> {
    let global_path = global_dir.join("global.db");
    MemoryStores::open_with_paths(
        workspace_root,
        workspace,
        embedder(),
        "mock".to_string(),
        &global_path,
    )
    .expect("open registry")
}

// ── Tests ───────────────────────────────────────────────────────────

#[tokio::test]
async fn workspace_root_equals_folder_root_aliases_stores() {
    // Single-folder open: workspace_root == folder_root, so the
    // workspace store and the folder store resolve to the same Arc.
    let global = TempDir::new().unwrap();
    let root = TempDir::new().unwrap();
    let ws = single_folder_workspace(root.path().to_path_buf());
    let stores = open_registry(root.path(), &ws, global.path());

    let workspace_store = stores.get(&StoreKind::Workspace).await.unwrap();
    let folder_store = stores
        .get(&StoreKind::Folder {
            repo_id: hash_path(root.path()),
        })
        .await
        .unwrap();
    assert!(
        Arc::ptr_eq(&workspace_store, &folder_store),
        "single-folder workspace must alias workspace and folder DBs"
    );
}

#[tokio::test]
async fn distinct_workspace_and_folder_use_distinct_stores() {
    // Workspace at /tmp/ws, library repo at /tmp/lib. Their DBs must
    // be distinct physical files.
    let global = TempDir::new().unwrap();
    let workspace_root = TempDir::new().unwrap();
    let library_root = TempDir::new().unwrap();

    let ws = workspace_with_library(
        workspace_root.path().to_path_buf(),
        library_root.path().to_path_buf(),
    );
    let stores = open_registry(workspace_root.path(), &ws, global.path());

    let workspace_store = stores.get(&StoreKind::Workspace).await.unwrap();
    let library_store = stores
        .get(&StoreKind::Folder {
            repo_id: hash_path(library_root.path()),
        })
        .await
        .unwrap();
    assert!(
        !Arc::ptr_eq(&workspace_store, &library_store),
        "library folder's DB must differ from workspace DB"
    );

    // Sanity: actual files exist where MemoryScope::from_context
    // says they should.
    assert!(workspace_root.path().join(".gaviero/memory.db").exists());
    assert!(library_root.path().join(".gaviero/memory.db").exists());
    assert!(global.path().join("global.db").exists());
}

#[tokio::test]
async fn cross_db_content_hash_dedup_returns_already_covered() {
    // Step 4 contract: writing the same content_hash at a narrower
    // scope when a broader scope (in a different DB) already has it
    // returns AlreadyCovered.
    let global = TempDir::new().unwrap();
    let workspace_root = TempDir::new().unwrap();
    let library_root = TempDir::new().unwrap();

    let ws = workspace_with_library(
        workspace_root.path().to_path_buf(),
        library_root.path().to_path_buf(),
    );
    let stores = open_registry(workspace_root.path(), &ws, global.path());

    let library_repo_id = hash_path(library_root.path());
    let content = "shared workspace fact about the library";
    let meta = WriteMeta::for_source(MemorySource::UserRemember).with_importance(0.8);

    // Plant at WORKSPACE scope (workspace DB).
    let inserted = stores
        .store_scoped(&WriteScope::Workspace, content, &meta)
        .await
        .unwrap();
    assert!(
        matches!(inserted, StoreResult::Inserted(_)),
        "first write should insert; got {inserted:?}"
    );

    // Now try to write the SAME content at REPO scope (library folder DB).
    // Broader-scope coverage probe must hit the workspace DB and return
    // AlreadyCovered.
    let outcome = stores
        .store_scoped(
            &WriteScope::Repo {
                repo_id: library_repo_id.clone(),
            },
            content,
            &meta,
        )
        .await
        .unwrap();
    assert!(
        matches!(outcome, StoreResult::AlreadyCovered),
        "narrower-scope write of the same content must yield AlreadyCovered \
         (broader scope lives in a *different* physical DB); got {outcome:?}"
    );

    // Sanity: the row really lives only in workspace DB.
    let workspace_store = stores.get(&StoreKind::Workspace).await.unwrap();
    let library_store = stores
        .get(&StoreKind::Folder {
            repo_id: library_repo_id,
        })
        .await
        .unwrap();
    let ws_rows = workspace_store
        .search_at_level(&ScopeFilter::Workspace, "", 50)
        .await
        .unwrap();
    let lib_rows = library_store
        .search_at_level(
            &ScopeFilter::Repo {
                repo_id: hash_path(library_root.path()),
            },
            "",
            50,
        )
        .await
        .unwrap();
    assert_eq!(ws_rows.len(), 1, "workspace DB should have 1 row");
    assert!(lib_rows.is_empty(), "library DB should have no rows");
}

#[tokio::test]
async fn library_repo_memory_shared_across_workspaces() {
    // The killer use case: same library repo opened from two
    // workspaces. A WriteScope::Repo write lands in the library's
    // DB and is visible from BOTH workspace registries.
    let global = TempDir::new().unwrap();
    let workspace_a = TempDir::new().unwrap();
    let workspace_b = TempDir::new().unwrap();
    let library_root = TempDir::new().unwrap();

    let ws_a = workspace_with_library(
        workspace_a.path().to_path_buf(),
        library_root.path().to_path_buf(),
    );
    let ws_b = workspace_with_library(
        workspace_b.path().to_path_buf(),
        library_root.path().to_path_buf(),
    );

    let stores_a = open_registry(workspace_a.path(), &ws_a, global.path());
    let stores_b = open_registry(workspace_b.path(), &ws_b, global.path());

    let repo_id = hash_path(library_root.path());

    // Write at REPO scope from workspace A.
    let meta = WriteMeta::for_source(MemorySource::UserRemember).with_importance(0.8);
    let res = stores_a
        .store_scoped(
            &WriteScope::Repo {
                repo_id: repo_id.clone(),
            },
            "library: prefer git2 over shelling out",
            &meta,
        )
        .await
        .unwrap();
    let inserted_id = match res {
        StoreResult::Inserted(id) => id,
        other => panic!("expected Inserted, got {other:?}"),
    };

    // From workspace B, query the library's folder store directly
    // and verify the row is visible.
    let lib_store_from_b = stores_b
        .get(&StoreKind::Folder {
            repo_id: repo_id.clone(),
        })
        .await
        .unwrap();
    let rows = lib_store_from_b
        .search_at_level(
            &ScopeFilter::Repo {
                repo_id: repo_id.clone(),
            },
            "",
            50,
        )
        .await
        .unwrap();
    let found = rows.iter().find(|m| m.id == inserted_id);
    assert!(
        found.is_some(),
        "row written from workspace A must be visible from workspace B \
         (both opened the same library folder)"
    );
    assert_eq!(
        found.unwrap().content,
        "library: prefer git2 over shelling out"
    );
}

#[tokio::test]
async fn unregistered_repo_id_errors_in_strict_mode() {
    // A WriteScope::Repo with an unknown repo_id (not listed in the
    // workspace) must error rather than silently routing to workspace.
    let global = TempDir::new().unwrap();
    let workspace_root = TempDir::new().unwrap();
    let ws = single_folder_workspace(workspace_root.path().to_path_buf());
    let stores = open_registry(workspace_root.path(), &ws, global.path());

    let phantom_repo = hash_path(std::path::Path::new("/nonexistent"));
    let res = stores
        .get(&StoreKind::Folder {
            repo_id: phantom_repo,
        })
        .await;
    assert!(
        res.is_err(),
        "strict registry must reject unknown repo_id; got {res:?}"
    );
}

#[tokio::test]
async fn registered_folder_lazy_opens_on_first_access() {
    // Folder DBs are pre-registered (path known at open time) but
    // lazy-opened on first `get`. Verify the file doesn't exist
    // until first access.
    let global = TempDir::new().unwrap();
    let workspace_root = TempDir::new().unwrap();
    let library_root = TempDir::new().unwrap();

    let ws = workspace_with_library(
        workspace_root.path().to_path_buf(),
        library_root.path().to_path_buf(),
    );
    let stores = open_registry(workspace_root.path(), &ws, global.path());

    let lib_db = library_root.path().join(".gaviero/memory.db");
    assert!(
        !lib_db.exists(),
        "folder DB should not be opened until first access"
    );

    let _ = stores
        .get(&StoreKind::Folder {
            repo_id: hash_path(library_root.path()),
        })
        .await
        .unwrap();

    assert!(
        lib_db.exists(),
        "folder DB should be opened on first access"
    );
}

#[tokio::test]
async fn workspace_folder_helper_routes_files_to_correct_folder() {
    // Workspace::folder_for_path is what call sites use to map a
    // file path → owning folder → repo_id → store. Verify it picks
    // the longest-matching folder when folders are nested.
    let outer = TempDir::new().unwrap();
    let inner = outer.path().join("vendored-lib");
    std::fs::create_dir_all(&inner).unwrap();

    let mut ws = Workspace::single_folder(outer.path().to_path_buf());
    ws.add_root(inner.clone(), Some("inner".into()));

    // A file inside the inner folder should resolve to the inner
    // folder, not the outer one.
    let file_in_inner = inner.join("src/lib.rs");
    std::fs::create_dir_all(file_in_inner.parent().unwrap()).unwrap();
    std::fs::write(&file_in_inner, "").unwrap();

    let resolved = ws.folder_for_path(&file_in_inner).unwrap();
    let resolved_canonical = resolved.canonicalize().unwrap();
    let inner_canonical = inner.canonicalize().unwrap();
    assert_eq!(resolved_canonical, inner_canonical);
}

#[tokio::test]
async fn worktree_path_resolves_to_parent_folder() {
    // Memory writes from inside a swarm worktree must land in the
    // parent folder's DB, not in a transient worktree DB.
    let global = TempDir::new().unwrap();
    let folder = TempDir::new().unwrap();

    // Construct a "worktree" path under the folder.
    let worktree_file = folder.path().join(".gaviero/worktrees/abc123/src/lib.rs");
    std::fs::create_dir_all(worktree_file.parent().unwrap()).unwrap();
    std::fs::write(&worktree_file, "").unwrap();

    let ws = single_folder_workspace(folder.path().to_path_buf());
    let stores = open_registry(folder.path(), &ws, global.path());

    let resolved = ws.folder_for_worktree_path(&worktree_file).unwrap();
    assert_eq!(
        resolved.canonicalize().unwrap(),
        folder.path().canonicalize().unwrap(),
        "worktree path must resolve to parent folder"
    );

    // A repo-scope write keyed by the parent folder's repo_id should
    // land in the folder DB.
    let meta = WriteMeta::for_source(MemorySource::UserRemember);
    let res = stores
        .store_scoped(
            &WriteScope::Repo {
                repo_id: hash_path(resolved),
            },
            "fact discovered inside a worktree",
            &meta,
        )
        .await
        .unwrap();
    assert!(matches!(res, StoreResult::Inserted(_)));
}

#[tokio::test]
async fn cross_db_retrieval_returns_rows_from_workspace_and_folder() {
    // Step 5 contract: MemoryStores::multi_scope_retrieve walks
    // every scope level, hits the right physical DB per level, and
    // merges results into one ranked pool.
    use gaviero_core::memory::{MemoryScope, RetrievalConfig, retrieve_for_chat_with_reranker};

    let global = TempDir::new().unwrap();
    let workspace_root = TempDir::new().unwrap();
    let library_root = TempDir::new().unwrap();

    let ws = workspace_with_library(
        workspace_root.path().to_path_buf(),
        library_root.path().to_path_buf(),
    );
    let stores = open_registry(workspace_root.path(), &ws, global.path());

    let library_repo_id = hash_path(library_root.path());
    let meta = WriteMeta::for_source(MemorySource::UserRemember).with_importance(0.8);

    // Plant ONE row in workspace DB (workspace scope).
    stores
        .store_scoped(
            &WriteScope::Workspace,
            "workspace fact about backend integration",
            &meta,
        )
        .await
        .unwrap();

    // Plant ONE row in folder DB (repo scope) — DIFFERENT content.
    stores
        .store_scoped(
            &WriteScope::Repo {
                repo_id: library_repo_id.clone(),
            },
            "library fact about git2 backend usage",
            &meta,
        )
        .await
        .unwrap();

    // Build a SearchConfig that walks workspace + folder DBs.
    let scope =
        MemoryScope::from_context(workspace_root.path(), Some(library_root.path()), None, None);
    let mut config = gaviero_core::memory::SearchConfig::new("backend", scope);
    config.similarity_threshold = 0.0; // accept everything for the test
    let _ = retrieve_for_chat_with_reranker; // silence unused
    let _ = RetrievalConfig::default; // silence unused

    let hits = stores.multi_scope_retrieve(&config).await.unwrap();
    assert!(
        hits.len() >= 2,
        "expected at least 2 hits from cross-DB retrieval; got {} (contents: {:?})",
        hits.len(),
        hits.iter().map(|m| &m.content).collect::<Vec<_>>()
    );
    let texts: Vec<&str> = hits.iter().map(|m| m.content.as_str()).collect();
    assert!(
        texts
            .iter()
            .any(|t| t.contains("workspace fact about backend integration")),
        "missing workspace-scope row in cross-DB results: {texts:?}"
    );
    assert!(
        texts
            .iter()
            .any(|t| t.contains("library fact about git2 backend usage")),
        "missing folder-scope row in cross-DB results: {texts:?}"
    );
}

#[tokio::test]
async fn cross_db_retrieval_dedup_by_content_hash_keeps_narrower_scope() {
    // Same exact content written at workspace AND repo scope (in
    // different DBs). Cross-DB merge should dedup by content_hash;
    // narrower scope (Repo, with higher scope_multiplier) wins.
    use gaviero_core::memory::MemoryScope;

    let global = TempDir::new().unwrap();
    let workspace_root = TempDir::new().unwrap();
    let library_root = TempDir::new().unwrap();

    let ws = workspace_with_library(
        workspace_root.path().to_path_buf(),
        library_root.path().to_path_buf(),
    );
    let stores = open_registry(workspace_root.path(), &ws, global.path());
    let library_repo_id = hash_path(library_root.path());
    let meta = WriteMeta::for_source(MemorySource::UserRemember).with_importance(0.8);

    // Note: cross-DB write dedup (Step 4) would normally collapse the
    // second write to AlreadyCovered. To exercise the *retrieval*
    // dedup, plant directly into both stores at their respective
    // scopes, bypassing the registry's dedup.
    let workspace_store = stores.get(&StoreKind::Workspace).await.unwrap();
    let folder_store = stores
        .get(&StoreKind::Folder {
            repo_id: library_repo_id.clone(),
        })
        .await
        .unwrap();
    let content = "shared identical fact";
    workspace_store
        .store_scoped(&WriteScope::Workspace, content, &meta)
        .await
        .unwrap();
    folder_store
        .store_scoped(
            &WriteScope::Repo {
                repo_id: library_repo_id.clone(),
            },
            content,
            &meta,
        )
        .await
        .unwrap();

    // Verify both rows exist independently before retrieval.
    assert_eq!(
        workspace_store
            .search_at_level(&ScopeFilter::Workspace, "", 50)
            .await
            .unwrap()
            .len(),
        1
    );
    assert_eq!(
        folder_store
            .search_at_level(
                &ScopeFilter::Repo {
                    repo_id: library_repo_id.clone(),
                },
                "",
                50,
            )
            .await
            .unwrap()
            .len(),
        1
    );

    // Cross-DB retrieval should yield exactly one row (deduped).
    let scope =
        MemoryScope::from_context(workspace_root.path(), Some(library_root.path()), None, None);
    let mut config = gaviero_core::memory::SearchConfig::new("shared identical fact", scope);
    config.similarity_threshold = 0.0;
    let hits = stores.multi_scope_retrieve(&config).await.unwrap();
    let matching: Vec<_> = hits.iter().filter(|m| m.content == content).collect();
    assert_eq!(
        matching.len(),
        1,
        "cross-DB content_hash dedup should collapse to 1 row; got {}",
        matching.len()
    );
    let kept = matching[0];
    // Narrower scope wins on equal similarity (scope_multiplier).
    assert_eq!(
        kept.scope_level,
        gaviero_core::memory::scope::SCOPE_REPO,
        "narrower scope (Repo) should win cross-scope dedup"
    );
}

#[tokio::test]
async fn consolidator_promotes_run_rows_into_correct_folder_db() {
    // Step 7 contract: a run row written into the workspace DB
    // should be promoted (via the Consolidator) into the correct
    // folder DB based on the WriteScope::Module/Repo target_store
    // routing — NOT into the workspace DB.
    use gaviero_core::memory::consolidation::Consolidator;

    let global = TempDir::new().unwrap();
    let workspace_root = TempDir::new().unwrap();
    let library_root = TempDir::new().unwrap();

    let ws = workspace_with_library(
        workspace_root.path().to_path_buf(),
        library_root.path().to_path_buf(),
    );
    let stores = open_registry(workspace_root.path(), &ws, global.path());

    let library_repo_id = hash_path(library_root.path());
    let run_id = "run-xyz";

    // Plant a run-scope memory directly into the workspace store
    // (simulating an agent's run-time observation).
    let workspace_store = stores.get(&StoreKind::Workspace).await.unwrap();
    let run_scope = WriteScope::Run {
        repo_id: library_repo_id.clone(),
        run_id: run_id.to_string(),
    };
    let meta = WriteMeta::for_source(MemorySource::SwarmConsolidated).with_importance(0.7); // > 0.4 threshold so it gets promoted
    workspace_store
        .store_scoped(&run_scope, "library: prefer git2", &meta)
        .await
        .unwrap();

    // Sanity: row is in workspace DB, not in library folder DB.
    let library_store = stores
        .get(&StoreKind::Folder {
            repo_id: library_repo_id.clone(),
        })
        .await
        .unwrap();
    let pre_lib = library_store
        .search_at_level(
            &ScopeFilter::Repo {
                repo_id: library_repo_id.clone(),
            },
            "",
            50,
        )
        .await
        .unwrap();
    assert!(pre_lib.is_empty(), "library DB should start empty");

    // Run consolidation phase 1.
    let consolidator = Consolidator::with_stores(stores.clone());
    let report = consolidator
        .consolidate_run(run_id, &library_repo_id)
        .await
        .unwrap();
    assert_eq!(
        report.promoted, 1,
        "exactly 1 run row should be promoted to repo scope"
    );

    // Allow the writer task time to drain.
    tokio::time::sleep(std::time::Duration::from_millis(80)).await;

    // The promoted row should now live in the LIBRARY folder DB,
    // not the workspace DB.
    let post_lib = library_store
        .search_at_level(
            &ScopeFilter::Repo {
                repo_id: library_repo_id.clone(),
            },
            "",
            50,
        )
        .await
        .unwrap();
    assert!(
        post_lib.iter().any(|m| m.content == "library: prefer git2"),
        "promoted row should appear in library folder DB; got {:?}",
        post_lib.iter().map(|m| &m.content).collect::<Vec<_>>()
    );

    // The promoted run row is retired from the workspace DB.
    let post_workspace_runs = workspace_store
        .search_at_level(
            &ScopeFilter::Run {
                repo_id: library_repo_id.clone(),
                run_id: run_id.to_string(),
            },
            "",
            50,
        )
        .await
        .unwrap();
    assert!(
        post_workspace_runs.is_empty(),
        "run rows should be cleared from workspace after promotion; got {} rows",
        post_workspace_runs.len()
    );
}

#[tokio::test]
async fn failed_promotion_keeps_the_run_row() {
    // Run triage retires only the rows it promoted or skipped for low
    // importance. A promotion that errs (here: the target repo is not
    // registered) leaves its run row in place.
    use gaviero_core::memory::consolidation::Consolidator;

    let global = TempDir::new().unwrap();
    let workspace_root = TempDir::new().unwrap();
    let ws = single_folder_workspace(workspace_root.path().to_path_buf());
    let stores = open_registry(workspace_root.path(), &ws, global.path());
    let workspace_store = stores.get(&StoreKind::Workspace).await.unwrap();

    let phantom_repo = hash_path(std::path::Path::new("/nonexistent"));
    let run_id = "run-fail";
    let run_scope = WriteScope::Run {
        repo_id: phantom_repo.clone(),
        run_id: run_id.to_string(),
    };
    let durable = WriteMeta::for_source(MemorySource::SwarmConsolidated).with_importance(0.7);
    let chatter = WriteMeta::for_source(MemorySource::SwarmConsolidated).with_importance(0.1);
    workspace_store
        .store_scoped(&run_scope, "durable finding that cannot be promoted", &durable)
        .await
        .unwrap();
    workspace_store
        .store_scoped(&run_scope, "low importance chatter", &chatter)
        .await
        .unwrap();

    let report = Consolidator::with_stores(stores.clone())
        .consolidate_run(run_id, &phantom_repo)
        .await
        .unwrap();
    assert_eq!(report.promoted + report.reinforced, 0);
    assert_eq!(report.pruned, 1, "only the low-importance row is retired");

    let left: Vec<String> = workspace_store
        .query_by_run(run_id)
        .await
        .unwrap()
        .into_iter()
        .map(|m| m.content)
        .collect();
    assert_eq!(left, vec!["durable finding that cannot be promoted".to_string()]);
}

#[tokio::test]
async fn run_triage_is_restorable() {
    // A row run triage retired is a soft delete: restoring its audit
    // row brings it back at run scope.
    use gaviero_core::memory::consolidation::Consolidator;
    use gaviero_core::memory::RestoreOutcome;

    let global = TempDir::new().unwrap();
    let workspace_root = TempDir::new().unwrap();
    let ws = single_folder_workspace(workspace_root.path().to_path_buf());
    let stores = open_registry(workspace_root.path(), &ws, global.path());
    let workspace_store = stores.get(&StoreKind::Workspace).await.unwrap();

    let repo_id = hash_path(workspace_root.path());
    let run_id = "run-restore";
    let run_scope = WriteScope::Run {
        repo_id: repo_id.clone(),
        run_id: run_id.to_string(),
    };
    let chatter = WriteMeta::for_source(MemorySource::SwarmConsolidated).with_importance(0.1);
    workspace_store
        .store_scoped(&run_scope, "low importance chatter", &chatter)
        .await
        .unwrap();

    let report = Consolidator::with_stores(stores.clone())
        .consolidate_run(run_id, &repo_id)
        .await
        .unwrap();
    assert_eq!(report.pruned, 1);
    assert!(workspace_store.query_by_run(run_id).await.unwrap().is_empty());

    let audit = workspace_store
        .recent_deletions(10)
        .await
        .unwrap()
        .into_iter()
        .find(|d| d.deleted_by == "run_triage")
        .expect("run triage writes a deletions audit row");
    assert_eq!(audit.reason.as_deref(), Some("run run-restore triage"));

    let outcome = workspace_store.restore_deletion(audit.id).await.unwrap();
    assert!(
        matches!(outcome, RestoreOutcome::Inserted { .. }),
        "restore should re-insert the row; got {outcome:?}"
    );
    let back: Vec<String> = workspace_store
        .query_by_run(run_id)
        .await
        .unwrap()
        .into_iter()
        .map(|m| m.content)
        .collect();
    assert_eq!(back, vec!["low importance chatter".to_string()]);
}

#[tokio::test]
async fn split_migration_moves_repo_rows_from_workspace_to_folder_db() {
    // Step 8 contract: opening a registry on a pre-v10 workspace DB
    // (with scope_level >= 2 rows tagged with a registered folder's
    // repo_id) MOVES those rows into the folder DB. The workspace DB
    // is left without those rows; the migration is stamped done.
    use gaviero_core::memory::MemoryStore;

    let global = TempDir::new().unwrap();
    let workspace_root = TempDir::new().unwrap();
    let library_root = TempDir::new().unwrap();
    let library_repo_id = hash_path(library_root.path());

    // 1. Pre-populate the workspace DB directly with a repo-scope row
    //    that belongs to the library folder. This simulates a pre-v10
    //    layout where everything lived in one DB.
    let ws_db_path = workspace_root.path().join(".gaviero/memory.db");
    std::fs::create_dir_all(ws_db_path.parent().unwrap()).unwrap();
    {
        let store = Arc::new(MemoryStore::open(&ws_db_path, embedder()).unwrap());
        let scope = WriteScope::Repo {
            repo_id: library_repo_id.clone(),
        };
        let meta = WriteMeta::for_source(MemorySource::UserRemember).with_importance(0.7);
        store
            .store_scoped(&scope, "pre-split repo fact about library", &meta)
            .await
            .unwrap();
        // Sanity: the row landed in workspace DB.
        let rows = store
            .search_at_level(
                &ScopeFilter::Repo {
                    repo_id: library_repo_id.clone(),
                },
                "",
                50,
            )
            .await
            .unwrap();
        assert_eq!(rows.len(), 1, "pre-migration: 1 row in workspace DB");
    }

    // 2. Open the registry — migration should fire.
    let ws = workspace_with_library(
        workspace_root.path().to_path_buf(),
        library_root.path().to_path_buf(),
    );
    let stores = open_registry(workspace_root.path(), &ws, global.path());

    // 3. The library DB should now own the row.
    let library_store = stores
        .get(&StoreKind::Folder {
            repo_id: library_repo_id.clone(),
        })
        .await
        .unwrap();
    let lib_rows = library_store
        .search_at_level(
            &ScopeFilter::Repo {
                repo_id: library_repo_id.clone(),
            },
            "",
            50,
        )
        .await
        .unwrap();
    assert_eq!(
        lib_rows.len(),
        1,
        "library DB should hold the migrated row; got {} (contents: {:?})",
        lib_rows.len(),
        lib_rows.iter().map(|m| &m.content).collect::<Vec<_>>()
    );
    assert_eq!(lib_rows[0].content, "pre-split repo fact about library");

    // 4. The workspace DB should no longer have it.
    let workspace_store = stores.get(&StoreKind::Workspace).await.unwrap();
    let ws_rows = workspace_store
        .search_at_level(
            &ScopeFilter::Repo {
                repo_id: library_repo_id.clone(),
            },
            "",
            50,
        )
        .await
        .unwrap();
    assert!(
        ws_rows.is_empty(),
        "workspace DB should no longer hold the row; got {}",
        ws_rows.len()
    );

    // 5. The migration should be stamped done — re-opening must be a no-op.
    let stamp = workspace_store
        .get_meta_value("split_v10_done")
        .await
        .unwrap();
    assert_eq!(stamp, Some("1".to_string()));
}

#[tokio::test]
async fn split_migration_is_idempotent() {
    // Re-opening a registry whose workspace DB is already at v10 must
    // not re-migrate anything.
    use gaviero_core::memory::MemoryStore;

    let global = TempDir::new().unwrap();
    let workspace_root = TempDir::new().unwrap();
    let library_root = TempDir::new().unwrap();
    let library_repo_id = hash_path(library_root.path());

    let ws_db_path = workspace_root.path().join(".gaviero/memory.db");
    std::fs::create_dir_all(ws_db_path.parent().unwrap()).unwrap();
    {
        let store = Arc::new(MemoryStore::open(&ws_db_path, embedder()).unwrap());
        let meta = WriteMeta::for_source(MemorySource::UserRemember);
        store
            .store_scoped(
                &WriteScope::Repo {
                    repo_id: library_repo_id.clone(),
                },
                "fact",
                &meta,
            )
            .await
            .unwrap();
    }

    let ws = workspace_with_library(
        workspace_root.path().to_path_buf(),
        library_root.path().to_path_buf(),
    );

    // First open: triggers migration.
    let _ = open_registry(workspace_root.path(), &ws, global.path());
    // Second open: must be a no-op (no panic, no data corruption).
    let stores2 = open_registry(workspace_root.path(), &ws, global.path());
    let library_store = stores2
        .get(&StoreKind::Folder {
            repo_id: library_repo_id.clone(),
        })
        .await
        .unwrap();
    // Library DB should still have exactly 1 row (not 2).
    let lib_rows = library_store
        .search_at_level(
            &ScopeFilter::Repo {
                repo_id: library_repo_id,
            },
            "",
            50,
        )
        .await
        .unwrap();
    assert_eq!(
        lib_rows.len(),
        1,
        "second open must not duplicate migrated rows; got {}",
        lib_rows.len()
    );
}

#[tokio::test]
async fn split_migration_skips_aliased_single_folder_workspace() {
    // When workspace_root == folder_root (single-folder open), the
    // workspace and folder DBs are aliased — there's nothing to
    // migrate, and the migration should silently no-op.
    use gaviero_core::memory::MemoryStore;

    let global = TempDir::new().unwrap();
    let root = TempDir::new().unwrap();
    let repo_id = hash_path(root.path());

    let ws_db_path = root.path().join(".gaviero/memory.db");
    std::fs::create_dir_all(ws_db_path.parent().unwrap()).unwrap();
    {
        let store = Arc::new(MemoryStore::open(&ws_db_path, embedder()).unwrap());
        let meta = WriteMeta::for_source(MemorySource::UserRemember);
        store
            .store_scoped(
                &WriteScope::Repo {
                    repo_id: repo_id.clone(),
                },
                "single-folder fact",
                &meta,
            )
            .await
            .unwrap();
    }

    let ws = single_folder_workspace(root.path().to_path_buf());
    let stores = open_registry(root.path(), &ws, global.path());
    let store = stores
        .get(&StoreKind::Folder {
            repo_id: repo_id.clone(),
        })
        .await
        .unwrap();
    let rows = store
        .search_at_level(&ScopeFilter::Repo { repo_id }, "", 50)
        .await
        .unwrap();
    assert_eq!(
        rows.len(),
        1,
        "aliased workspace must keep its 1 row intact"
    );
}

#[tokio::test]
async fn detect_mismatches_flags_per_db_embedder_drift() {
    // Step 9 contract: when a registered store's `_gaviero_meta.embedder_model`
    // stamp differs from the registry's configured embedder, it shows up
    // in `detect_mismatches`. Aligned stores do NOT show up.
    use gaviero_core::memory::MemoryStore;

    let global = TempDir::new().unwrap();
    let workspace_root = TempDir::new().unwrap();
    let library_root = TempDir::new().unwrap();
    let library_repo_id = hash_path(library_root.path());

    // Pre-populate the LIBRARY DB with a row stamped under embedder
    // "old-model" — simulates the user having opened this folder
    // previously with a different embedder.
    let lib_db = library_root.path().join(".gaviero/memory.db");
    std::fs::create_dir_all(lib_db.parent().unwrap()).unwrap();
    {
        let store = MemoryStore::open(&lib_db, embedder_named("old-model")).unwrap();
        // Force the meta stamp by inserting one row (the open-time
        // back-fill only stamps when there are no embedded rows yet,
        // so writing one row guarantees the stamp).
        let meta = WriteMeta::for_source(MemorySource::UserRemember);
        store
            .store_scoped(
                &WriteScope::Repo {
                    repo_id: library_repo_id.clone(),
                },
                "row stamped under old-model",
                &meta,
            )
            .await
            .unwrap();
        // Explicitly stamp to ensure the meta key is set even if the
        // back-fill heuristic missed.
        store
            .set_meta_value("embedder_model", "old-model")
            .await
            .unwrap();
    }

    // Open the registry with the NEW embedder ("mock"). The library
    // store's stamp says "old-model", so detect_mismatches must flag it.
    let ws = workspace_with_library(
        workspace_root.path().to_path_buf(),
        library_root.path().to_path_buf(),
    );
    let stores = open_registry(workspace_root.path(), &ws, global.path());
    // Force-open the library store so it's in the opened set.
    let _ = stores
        .get(&StoreKind::Folder {
            repo_id: library_repo_id,
        })
        .await
        .unwrap();

    let mismatches = stores.detect_mismatches().await;
    let library_mismatch = mismatches
        .iter()
        .find(|m| m.stored == "old-model" && m.configured == "mock");
    assert!(
        library_mismatch.is_some(),
        "library DB embedder mismatch must be reported; got {:?}",
        mismatches
    );
}

#[tokio::test]
async fn bootstrap_init_workspace_stores_with_two_folders_writes_to_correct_dbs() {
    // End-to-end bootstrap test: load a .gaviero-workspace file
    // describing two folders (a workspace project + a shared library
    // repo), call init_workspace_stores_with_embedder_name (the same
    // entry point the TUI/CLI bootstrap uses), then write at Repo
    // scope to each folder's repo_id and verify the rows land in the
    // correct per-folder DB file.
    //
    // This is the "real production wiring" smoke test for the
    // multi-DB layout.

    // Override the global DB path via the env var path. dirs::config_dir
    // can't be overridden, so we point HOME (or XDG_CONFIG_HOME) at a
    // tempdir for the duration of this test.
    let global_home = TempDir::new().unwrap();
    // SAFETY: Tests run sequentially within a process unless `cargo
    // test --test-threads`. `multi_db_memory` is the only test setting
    // these vars, and we restore on drop via the TempDir.
    // SAFETY: env var mutation in a test, single-threaded by default.
    unsafe {
        std::env::set_var("XDG_CONFIG_HOME", global_home.path());
        std::env::set_var("HOME", global_home.path());
    }

    // Build a .gaviero-workspace file with two folders.
    let workspace_root = TempDir::new().unwrap();
    let library_root = TempDir::new().unwrap();
    let project_folder = workspace_root.path().join("project");
    std::fs::create_dir_all(&project_folder).unwrap();

    let ws_file = workspace_root.path().join("test.gaviero-workspace");
    let ws_json = serde_json::json!({
        "folders": [
            { "path": project_folder.to_string_lossy(), "name": "Project" },
            { "path": library_root.path().to_string_lossy(), "name": "Library" }
        ],
        "settings": {}
    });
    std::fs::write(&ws_file, serde_json::to_string_pretty(&ws_json).unwrap()).unwrap();

    let workspace = Workspace::load(&ws_file).unwrap();
    assert_eq!(workspace.folders().len(), 2);

    // Bootstrap (this is what the TUI / CLI calls).
    // We can't construct a real ONNX embedder in tests, so route via
    // a custom MemoryStores::open_with_embedder using a TestEmbedder.
    let stores = gaviero_core::memory::MemoryStores::open_with_paths(
        workspace_root.path(),
        &workspace,
        embedder(),
        "mock".to_string(),
        &global_home.path().join("global.db"),
    )
    .expect("registry open from workspace file");

    // Verify both folders' repo_ids resolve to distinct stores.
    let project_repo_id = hash_path(&project_folder);
    let library_repo_id = hash_path(library_root.path());
    let project_store = stores
        .get(&StoreKind::Folder {
            repo_id: project_repo_id.clone(),
        })
        .await
        .unwrap();
    let library_store = stores
        .get(&StoreKind::Folder {
            repo_id: library_repo_id.clone(),
        })
        .await
        .unwrap();
    assert!(
        !Arc::ptr_eq(&project_store, &library_store),
        "two distinct workspace folders must have distinct stores"
    );

    // Write to project folder; verify it lands ONLY in project DB.
    let meta = WriteMeta::for_source(MemorySource::UserRemember).with_importance(0.7);
    stores
        .store_scoped(
            &WriteScope::Repo {
                repo_id: project_repo_id.clone(),
            },
            "project-only fact",
            &meta,
        )
        .await
        .unwrap();
    stores
        .store_scoped(
            &WriteScope::Repo {
                repo_id: library_repo_id.clone(),
            },
            "library-only fact",
            &meta,
        )
        .await
        .unwrap();

    let project_rows = project_store
        .search_at_level(
            &ScopeFilter::Repo {
                repo_id: project_repo_id,
            },
            "",
            50,
        )
        .await
        .unwrap();
    let library_rows = library_store
        .search_at_level(
            &ScopeFilter::Repo {
                repo_id: library_repo_id,
            },
            "",
            50,
        )
        .await
        .unwrap();

    assert_eq!(
        project_rows.len(),
        1,
        "project DB must have exactly its 1 row"
    );
    assert_eq!(project_rows[0].content, "project-only fact");
    assert_eq!(
        library_rows.len(),
        1,
        "library DB must have exactly its 1 row"
    );
    assert_eq!(library_rows[0].content, "library-only fact");

    // Verify the actual files exist where MemoryScope::from_context
    // documents them.
    assert!(project_folder.join(".gaviero/memory.db").exists());
    assert!(library_root.path().join(".gaviero/memory.db").exists());
    assert!(workspace_root.path().join(".gaviero/memory.db").exists());
}

// ── BUG-2: TurnComplete scope routing ───────────────────────────────
//
// `WriterMessage::TurnComplete` used to be handed a single
// `Arc<MemoryStore>` (the workspace store), so every annotation flag and
// every extractor row landed in the workspace DB regardless of the scope
// the flag declared. Retrieval asks the *global* store for Global-level
// rows and the *folder* store for Repo/Module-level rows, so those rows
// were write-only. These two tests pin the routing.

#[tokio::test]
async fn turn_complete_global_scope_flag_lands_in_global_store() {
    const FLAG_TEXT: &str = "global-scope flag emitted by a chat turn";

    let global = TempDir::new().unwrap();
    let workspace_root = TempDir::new().unwrap();
    let library_root = TempDir::new().unwrap();
    let ws = workspace_with_library(
        workspace_root.path().to_path_buf(),
        library_root.path().to_path_buf(),
    );
    let stores = open_registry(workspace_root.path(), &ws, global.path());

    // `llm: None` is deliberate: process_turn_complete handles the
    // annotation block *before* the no-LLM fallback returns, so the
    // routing under test does not need an extraction backend.
    let writer = spawn_writer_task(WriterConfig {
        stores: stores.clone(),
        llm: None,
        observer: None,
        manifest_observer: None,
    });

    writer
        .enqueue(WriterMessage::TurnComplete {
            session_id: "session-1".into(),
            turn_id: "turn-1".into(),
            repo_id: hash_path(library_root.path()),
            module_path: None,
            run_id: "run-1".into(),
            transcript: "user: why?\nassistant: because.".into(),
            annotations: Some(annotations_with_flag("global", FLAG_TEXT)),
        })
        .unwrap();
    writer.flush().await.unwrap();

    let global_store = stores.get(&StoreKind::Global).await.unwrap();
    let workspace_store = stores.get(&StoreKind::Workspace).await.unwrap();

    let global_rows = global_store
        .search_at_level(&ScopeFilter::Global, "", 50)
        .await
        .unwrap();
    assert!(
        global_rows.iter().any(|m| m.content == FLAG_TEXT),
        "a `\"scope\": \"global\"` flag must be written to the global DB; \
         global rows were {:?}",
        global_rows.iter().map(|m| &m.content).collect::<Vec<_>>()
    );

    let misfiled = workspace_store
        .search_at_level(&ScopeFilter::Global, "", 50)
        .await
        .unwrap();
    assert!(
        misfiled.iter().all(|m| m.content != FLAG_TEXT),
        "global-scope flag must not be parked in the workspace DB — \
         retrieval never queries the workspace store at Global level"
    );
}

#[tokio::test]
async fn turn_complete_repo_scope_flag_lands_in_folder_store() {
    const FLAG_TEXT: &str = "repo-scope flag emitted by a chat turn";

    let global = TempDir::new().unwrap();
    let workspace_root = TempDir::new().unwrap();
    let library_root = TempDir::new().unwrap();
    let ws = workspace_with_library(
        workspace_root.path().to_path_buf(),
        library_root.path().to_path_buf(),
    );
    let stores = open_registry(workspace_root.path(), &ws, global.path());
    let library_repo_id = hash_path(library_root.path());

    let writer = spawn_writer_task(WriterConfig {
        stores: stores.clone(),
        llm: None,
        observer: None,
        manifest_observer: None,
    });

    writer
        .enqueue(WriterMessage::TurnComplete {
            session_id: "session-1".into(),
            turn_id: "turn-1".into(),
            repo_id: library_repo_id.clone(),
            module_path: None,
            run_id: "run-1".into(),
            transcript: "user: why?\nassistant: because.".into(),
            annotations: Some(annotations_with_flag("repo", FLAG_TEXT)),
        })
        .unwrap();
    writer.flush().await.unwrap();

    let folder_store = stores
        .get(&StoreKind::Folder {
            repo_id: library_repo_id.clone(),
        })
        .await
        .unwrap();
    let workspace_store = stores.get(&StoreKind::Workspace).await.unwrap();

    let folder_rows = folder_store
        .search_at_level(
            &ScopeFilter::Repo {
                repo_id: library_repo_id.clone(),
            },
            "",
            50,
        )
        .await
        .unwrap();
    assert!(
        folder_rows.iter().any(|m| m.content == FLAG_TEXT),
        "a `\"scope\": \"repo\"` flag must be written to the owning folder DB; \
         folder rows were {:?}",
        folder_rows.iter().map(|m| &m.content).collect::<Vec<_>>()
    );

    let misfiled = workspace_store
        .search_at_level(
            &ScopeFilter::Repo {
                repo_id: library_repo_id,
            },
            "",
            50,
        )
        .await
        .unwrap();
    assert!(
        misfiled.iter().all(|m| m.content != FLAG_TEXT),
        "repo-scope flag must not be parked in the workspace DB"
    );
}

#[tokio::test]
async fn panel_edit_pin_targets_owning_store() {
    use gaviero_core::memory::scope::SCOPE_GLOBAL;
    use gaviero_core::memory::writer::PanelEditOp;

    let global = TempDir::new().unwrap();
    let workspace_root = TempDir::new().unwrap();
    let ws = single_folder_workspace(workspace_root.path().to_path_buf());
    let stores = open_registry(workspace_root.path(), &ws, global.path());

    let global_store = stores.get(&StoreKind::Global).await.unwrap();
    let workspace_store = stores.get(&StoreKind::Workspace).await.unwrap();

    // Both DBs get a row first, so both hand out the same low rowid —
    // that collision is the whole reason PanelEdit has to carry scope.
    let meta = WriteMeta::for_source(MemorySource::LlmAnnotated).with_importance(0.6);
    let workspace_id = match stores
        .store_scoped(&WriteScope::Workspace, "workspace decoy row", &meta)
        .await
        .unwrap()
    {
        StoreResult::Inserted(id) => id,
        other => panic!("workspace insert should succeed, got {other:?}"),
    };
    let global_id = match stores
        .store_scoped(&WriteScope::Global, "global row to pin", &meta)
        .await
        .unwrap()
    {
        StoreResult::Inserted(id) => id,
        other => panic!("global insert should succeed, got {other:?}"),
    };
    assert_eq!(
        global_id, workspace_id,
        "precondition: independent rowid spaces must hand out the same id"
    );

    let writer = spawn_writer_task(WriterConfig {
        stores: stores.clone(),
        llm: None,
        observer: None,
        manifest_observer: None,
    });
    writer
        .enqueue(WriterMessage::PanelEdit {
            op: PanelEditOp::Pin {
                memory_id: global_id,
                trust_score: 1.0,
            },
            scope_level: SCOPE_GLOBAL,
            repo_id: None,
            ack: None,
        })
        .unwrap();
    writer.flush().await.unwrap();

    let global_row = global_store
        .get_memory_row(global_id)
        .await
        .unwrap()
        .expect("global row still present");
    assert_eq!(
        global_row.trust_score, 1.0,
        "pin must raise trust on the row in the global DB"
    );

    let workspace_row = workspace_store
        .get_memory_row(workspace_id)
        .await
        .unwrap()
        .expect("workspace row still present");
    assert_eq!(
        workspace_row.trust_score,
        MemorySource::LlmAnnotated.default_trust(),
        "the same-id row in the workspace DB must be untouched"
    );
}

#[tokio::test]
async fn panel_edit_with_unresolvable_scope_is_refused() {
    use gaviero_core::memory::scope::SCOPE_REPO;
    use gaviero_core::memory::writer::PanelEditOp;

    let global = TempDir::new().unwrap();
    let workspace_root = TempDir::new().unwrap();
    let ws = single_folder_workspace(workspace_root.path().to_path_buf());
    let stores = open_registry(workspace_root.path(), &ws, global.path());

    let meta = WriteMeta::for_source(MemorySource::LlmAnnotated).with_importance(0.6);
    let workspace_id = match stores
        .store_scoped(&WriteScope::Workspace, "must not be touched", &meta)
        .await
        .unwrap()
    {
        StoreResult::Inserted(id) => id,
        other => panic!("workspace insert should succeed, got {other:?}"),
    };

    let writer = spawn_writer_task(WriterConfig {
        stores: stores.clone(),
        llm: None,
        observer: None,
        manifest_observer: None,
    });
    let (tx, rx) = tokio::sync::oneshot::channel();
    writer
        .enqueue(WriterMessage::PanelEdit {
            // Repo scope without a repo_id is unresolvable.
            op: PanelEditOp::Pin {
                memory_id: workspace_id,
                trust_score: 1.0,
            },
            scope_level: SCOPE_REPO,
            repo_id: None,
            ack: Some(tx),
        })
        .unwrap();
    let result = rx.await.expect("writer acks");
    assert!(
        result.is_err(),
        "an unresolvable (scope_level, repo_id) pair must error, not fall back \
         to the workspace store; got {result:?}"
    );

    let row = stores
        .get(&StoreKind::Workspace)
        .await
        .unwrap()
        .get_memory_row(workspace_id)
        .await
        .unwrap()
        .expect("workspace row still present");
    assert_eq!(
        row.trust_score,
        MemorySource::LlmAnnotated.default_trust(),
        "refused edit must not have mutated the workspace row"
    );
}

// ── Stable folder ids (`.gaviero/repo-id`) ─────────────────────────

const ID_A: &str = "aaaaaaaaaaaa";
const ID_B: &str = "bbbbbbbbbbbb";
const ID_C: &str = "cccccccccccc";

fn db_of(folder: &std::path::Path) -> PathBuf {
    folder.join(".gaviero/memory.db")
}

fn id_file(folder: &std::path::Path) -> Option<String> {
    std::fs::read_to_string(folder.join(".gaviero/repo-id"))
        .ok()
        .map(|s| s.trim().to_string())
}

fn write_id_file(folder: &std::path::Path, id: &str) {
    std::fs::create_dir_all(folder.join(".gaviero")).unwrap();
    std::fs::write(folder.join(".gaviero/repo-id"), format!("{id}\n")).unwrap();
}

fn repo(id: &str) -> WriteScope {
    WriteScope::Repo {
        repo_id: id.to_string(),
    }
}

fn module(id: &str, path: &str) -> WriteScope {
    WriteScope::Module {
        repo_id: id.to_string(),
        module_path: path.to_string(),
    }
}

/// Write rows straight into the DB at `db` (created when missing).
async fn seed(db: &std::path::Path, rows: &[(WriteScope, &str)]) {
    use gaviero_core::memory::MemoryStore;
    std::fs::create_dir_all(db.parent().unwrap()).unwrap();
    let store = MemoryStore::open(db, embedder()).unwrap();
    let meta = WriteMeta::for_source(MemorySource::LlmAnnotated).with_importance(0.7);
    for (scope, text) in rows {
        let res = store.store_scoped(scope, text, &meta).await.unwrap();
        assert!(matches!(res, StoreResult::Inserted(_)), "seed {text}: {res:?}");
    }
}

/// `(content, repo_id, scope_path)` of every memory row, by content.
fn rows_of(db: &std::path::Path) -> Vec<(String, Option<String>, String)> {
    let conn = rusqlite::Connection::open(db).unwrap();
    let mut stmt = conn
        .prepare("SELECT content, repo_id, scope_path FROM memories ORDER BY content")
        .unwrap();
    stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
        .unwrap()
        .collect::<rusqlite::Result<Vec<_>>>()
        .unwrap()
}

#[tokio::test]
async fn moved_project_finds_its_old_memories() {
    let global = TempDir::new().unwrap();
    let parent = TempDir::new().unwrap();
    let old_dir = parent.path().join("project");
    std::fs::create_dir_all(&old_dir).unwrap();
    let old_id = gaviero_core::memory::repo_id_for_folder(&old_dir);
    {
        let ws = single_folder_workspace(old_dir.clone());
        let stores = open_registry(&old_dir, &ws, global.path());
        let meta = WriteMeta::for_source(MemorySource::LlmAnnotated).with_importance(0.7);
        let res = stores
            .store_scoped(&repo(&old_id), "the lexer owns token spans", &meta)
            .await
            .unwrap();
        assert!(matches!(res, StoreResult::Inserted(_)));
    }

    let new_dir = parent.path().join("project-moved");
    std::fs::rename(&old_dir, &new_dir).unwrap();
    let ws = single_folder_workspace(new_dir.clone());
    let stores = open_registry(&new_dir, &ws, global.path());

    let id = gaviero_core::memory::repo_id_for_folder(&new_dir);
    assert_eq!(id, old_id, "the moved folder keeps the id its memories use");
    assert_ne!(id, hash_path(&new_dir));
    let store = stores
        .get(&StoreKind::Folder { repo_id: id.clone() })
        .await
        .unwrap();
    let found = store
        .search_at_level(&ScopeFilter::Repo { repo_id: id }, "", 50)
        .await
        .unwrap();
    assert_eq!(found.len(), 1, "{found:?}");
    assert_eq!(found[0].content, "the lexer owns token spans");
}

#[tokio::test]
async fn majority_id_is_adopted_and_strays_are_rekeyed() {
    let global = TempDir::new().unwrap();
    let root = TempDir::new().unwrap();
    seed(
        &db_of(root.path()),
        &[
            (repo(ID_A), "alpha one decision about parsing"),
            (repo(ID_A), "alpha two decision about rendering"),
            (module(ID_A, "crates/x"), "alpha three module convention"),
            (module(ID_B, "crates/y"), "bravo stray module gotcha"),
        ],
    )
    .await;

    let ws = single_folder_workspace(root.path().to_path_buf());
    let _stores = open_registry(root.path(), &ws, global.path());

    assert_eq!(id_file(root.path()).as_deref(), Some(ID_A));
    let rows = rows_of(&db_of(root.path()));
    assert_eq!(rows.len(), 4);
    for (content, repo_id, _) in &rows {
        assert_eq!(repo_id.as_deref(), Some(ID_A), "{content}");
    }
    let path_of = |c: &str| rows.iter().find(|r| r.0 == c).unwrap().2.clone();
    assert_eq!(path_of("bravo stray module gotcha"), format!("repo:{ID_A}/module:crates/y"));
    assert_eq!(path_of("alpha three module convention"), format!("repo:{ID_A}/module:crates/x"));
    assert_eq!(path_of("alpha one decision about parsing"), format!("repo:{ID_A}"));
}

#[tokio::test]
async fn history_rows_keep_their_old_id() {
    use gaviero_core::memory::{MemoryKind, MemoryStore, MemoryType};
    let global = TempDir::new().unwrap();
    let root = TempDir::new().unwrap();
    seed(
        &db_of(root.path()),
        &[
            (repo(ID_A), "alpha one decision about parsing"),
            (repo(ID_A), "alpha two decision about rendering"),
            (repo(ID_B), "bravo stray repo fact"),
        ],
    )
    .await;
    {
        let store = MemoryStore::open(&db_of(root.path()), embedder()).unwrap();
        let meta = WriteMeta::for_source(MemorySource::RawTranscript)
            .with_kind(MemoryKind::History)
            .with_type(MemoryType::Factual)
            .with_importance(1.0);
        let scope = WriteScope::Run {
            repo_id: ID_B.to_string(),
            run_id: "conv-1".to_string(),
        };
        store
            .store_scoped(&scope, "user: hi\nassistant: hello", &meta)
            .await
            .unwrap();
    }

    let ws = single_folder_workspace(root.path().to_path_buf());
    let _stores = open_registry(root.path(), &ws, global.path());

    let rows = rows_of(&db_of(root.path()));
    let get = |c: &str| rows.iter().find(|r| r.0 == c).unwrap().clone();
    let history = get("user: hi\nassistant: hello");
    assert_eq!(history.1.as_deref(), Some(ID_B), "history rows are immutable");
    assert_eq!(history.2, format!("repo:{ID_B}/run:conv-1"));
    assert_eq!(get("bravo stray repo fact").1.as_deref(), Some(ID_A));
}

#[tokio::test]
async fn another_folders_rows_are_left_alone() {
    let global = TempDir::new().unwrap();
    let ws_root = TempDir::new().unwrap();
    let lib_root = TempDir::new().unwrap();
    write_id_file(lib_root.path(), ID_C);
    seed(
        &db_of(ws_root.path()),
        &[
            (repo(ID_A), "alpha one decision about parsing"),
            (repo(ID_A), "alpha two decision about rendering"),
            (repo(ID_C), "charlie library fact"),
        ],
    )
    .await;

    let ws = workspace_with_library(ws_root.path().to_path_buf(), lib_root.path().to_path_buf());
    let _stores = open_registry(ws_root.path(), &ws, global.path());

    assert_eq!(id_file(ws_root.path()).as_deref(), Some(ID_A));
    assert_eq!(id_file(lib_root.path()).as_deref(), Some(ID_C));
    // The split migration may have moved the library row into the library
    // DB; wherever it is, it still carries the library's id.
    let mut all = rows_of(&db_of(ws_root.path()));
    if db_of(lib_root.path()).exists() {
        all.extend(rows_of(&db_of(lib_root.path())));
    }
    let lib_row = all.iter().find(|r| r.0 == "charlie library fact").unwrap();
    assert_eq!(lib_row.1.as_deref(), Some(ID_C));
    assert_eq!(lib_row.2, format!("repo:{ID_C}"));
}

#[tokio::test]
async fn copied_id_is_replaced_by_path_hash() {
    use gaviero_core::memory::MemoryStore;
    let global = TempDir::new().unwrap();
    let ws_root = TempDir::new().unwrap();
    let lib_root = TempDir::new().unwrap();
    write_id_file(ws_root.path(), ID_A);
    write_id_file(lib_root.path(), ID_A);
    std::fs::create_dir_all(lib_root.path().join(".gaviero")).unwrap();
    drop(MemoryStore::open(&db_of(lib_root.path()), embedder()).unwrap());

    let ws = workspace_with_library(ws_root.path().to_path_buf(), lib_root.path().to_path_buf());
    let _stores = open_registry(ws_root.path(), &ws, global.path());

    assert_eq!(id_file(ws_root.path()).as_deref(), Some(ID_A));
    let lib_id = id_file(lib_root.path()).unwrap();
    assert_eq!(lib_id, hash_path(lib_root.path()));
    assert_ne!(lib_id, ID_A);
}

#[tokio::test]
async fn no_database_writes_no_id_file() {
    let global = TempDir::new().unwrap();
    let ws_root = TempDir::new().unwrap();
    let lib_root = TempDir::new().unwrap();
    let ws = workspace_with_library(ws_root.path().to_path_buf(), lib_root.path().to_path_buf());
    let _stores = open_registry(ws_root.path(), &ws, global.path());

    assert!(!db_of(lib_root.path()).exists());
    assert_eq!(id_file(lib_root.path()), None, "a folder without a DB gets no id file");
    // The workspace DB exists but holds no repo rows: nothing to pin.
    assert_eq!(id_file(ws_root.path()), None);
}

#[tokio::test]
async fn backup_is_made_once_before_rekey() {
    let global = TempDir::new().unwrap();
    let root = TempDir::new().unwrap();
    seed(
        &db_of(root.path()),
        &[
            (repo(ID_A), "alpha one decision about parsing"),
            (repo(ID_A), "alpha two decision about rendering"),
            (repo(ID_B), "bravo stray repo fact"),
        ],
    )
    .await;
    let ws = single_folder_workspace(root.path().to_path_buf());
    drop(open_registry(root.path(), &ws, global.path()));

    let backup = global.path().join("memory-backups").join(format!("{ID_A}.db"));
    assert!(backup.is_file(), "backup written before the re-key");
    let backed_up = rows_of(&backup);
    let bravo = backed_up.iter().find(|r| r.0 == "bravo stray repo fact").unwrap();
    assert_eq!(bravo.1.as_deref(), Some(ID_B), "the backup holds the old ids");

    // A later stray (an un-upgraded machine) is moved too; the first backup
    // stays as it was.
    seed(&db_of(root.path()), &[(repo(ID_C), "charlie late stray fact")]).await;
    drop(open_registry(root.path(), &ws, global.path()));
    let rows = rows_of(&db_of(root.path()));
    let charlie = rows.iter().find(|r| r.0 == "charlie late stray fact").unwrap();
    assert_eq!(charlie.1.as_deref(), Some(ID_A));
    let backed_up = rows_of(&backup);
    assert!(
        backed_up.iter().all(|r| r.0 != "charlie late stray fact"),
        "the first backup is never overwritten"
    );
}

#[tokio::test]
async fn failed_backup_skips_rekey() {
    let global = TempDir::new().unwrap();
    let root = TempDir::new().unwrap();
    std::fs::write(global.path().join("memory-backups"), "not a directory").unwrap();
    seed(
        &db_of(root.path()),
        &[
            (repo(ID_A), "alpha one decision about parsing"),
            (repo(ID_A), "alpha two decision about rendering"),
            (repo(ID_B), "bravo stray repo fact"),
        ],
    )
    .await;
    let ws = single_folder_workspace(root.path().to_path_buf());
    let _stores = open_registry(root.path(), &ws, global.path());

    assert_eq!(id_file(root.path()).as_deref(), Some(ID_A));
    let rows = rows_of(&db_of(root.path()));
    let bravo = rows.iter().find(|r| r.0 == "bravo stray repo fact").unwrap();
    assert_eq!(bravo.1.as_deref(), Some(ID_B), "no backup, no re-key");
}

#[tokio::test]
async fn repo_id_file_arriving_mid_session_still_resolves() {
    let global = TempDir::new().unwrap();
    let ws_root = TempDir::new().unwrap();
    let lib_root = TempDir::new().unwrap();
    let ws = workspace_with_library(ws_root.path().to_path_buf(), lib_root.path().to_path_buf());
    let stores = open_registry(ws_root.path(), &ws, global.path());

    let registered = stores
        .get(&StoreKind::Folder {
            repo_id: hash_path(lib_root.path()),
        })
        .await
        .unwrap();
    write_id_file(lib_root.path(), ID_B);
    let by_new_id = stores
        .get(&StoreKind::Folder {
            repo_id: ID_B.to_string(),
        })
        .await
        .unwrap();
    assert!(Arc::ptr_eq(&registered, &by_new_id), "one folder, one DB");
}

// ── Panel set-scope / edit-text: write first, then soft-delete (C4) ──

/// Send one panel edit and wait for its ack.
async fn panel_edit(
    writer: &gaviero_core::memory::WriterHandle,
    op: gaviero_core::memory::writer::PanelEditOp,
    scope_level: i32,
    repo_id: Option<String>,
) -> Result<gaviero_core::memory::WriteResult, String> {
    let (tx, rx) = tokio::sync::oneshot::channel();
    writer
        .enqueue(WriterMessage::PanelEdit {
            op,
            scope_level,
            repo_id,
            ack: Some(tx),
        })
        .unwrap();
    rx.await.expect("panel edit ack")
}

fn writer_for(stores: &Arc<MemoryStores>) -> gaviero_core::memory::WriterHandle {
    spawn_writer_task(WriterConfig {
        stores: stores.clone(),
        llm: None,
        observer: None,
        manifest_observer: None,
    })
}

fn inserted(r: StoreResult) -> i64 {
    match r {
        StoreResult::Inserted(id) => id,
        other => panic!("expected an insert, got {other:?}"),
    }
}

#[tokio::test]
async fn set_scope_repo_to_global_lands_in_the_global_store() {
    use gaviero_core::memory::scope::SCOPE_REPO;
    use gaviero_core::memory::writer::PanelEditOp;
    use gaviero_core::memory::{MemoryScope, RetrievalConfig, WriteResult, retrieve_ranked};

    let global = TempDir::new().unwrap();
    let workspace_root = TempDir::new().unwrap();
    let library_root = TempDir::new().unwrap();
    let ws = workspace_with_library(
        workspace_root.path().to_path_buf(),
        library_root.path().to_path_buf(),
    );
    let stores = open_registry(workspace_root.path(), &ws, global.path());
    let library_repo_id = hash_path(library_root.path());
    let library_store = stores
        .get(&StoreKind::Folder {
            repo_id: library_repo_id.clone(),
        })
        .await
        .unwrap();

    let text = "library: prefer git2 over shelling out to git";
    let meta = WriteMeta::for_source(MemorySource::LlmAnnotated).with_importance(0.7);
    let old_id = inserted(
        stores
            .store_scoped(
                &WriteScope::Repo {
                    repo_id: library_repo_id.clone(),
                },
                text,
                &meta,
            )
            .await
            .unwrap(),
    );

    let writer = writer_for(&stores);
    let res = panel_edit(
        &writer,
        PanelEditOp::SetScope {
            memory_id: old_id,
            new_scope: WriteScope::Global,
        },
        SCOPE_REPO,
        Some(library_repo_id.clone()),
    )
    .await;
    assert!(matches!(res, Ok(WriteResult::Inserted(_))), "got {res:?}");

    assert!(
        library_store.get_memory_row(old_id).await.unwrap().is_none(),
        "the old row leaves the folder DB"
    );
    let scope = MemoryScope::from_context(
        workspace_root.path(),
        Some(library_root.path()),
        None,
        None,
    );
    let out = retrieve_ranked(&stores, &scope, text, 10, &RetrievalConfig::default(), None, None)
        .await
        .unwrap();
    let hit = out
        .items
        .iter()
        .find(|m| m.content == text)
        .expect("the moved row is retrieved");
    assert_eq!(hit.scope_level, 0, "it is retrieved at global level");
}

#[tokio::test]
async fn set_scope_already_covered_keeps_the_row() {
    use gaviero_core::memory::scope::SCOPE_REPO;
    use gaviero_core::memory::writer::PanelEditOp;

    let global = TempDir::new().unwrap();
    let workspace_root = TempDir::new().unwrap();
    let ws = single_folder_workspace(workspace_root.path().to_path_buf());
    let stores = open_registry(workspace_root.path(), &ws, global.path());
    let repo_id = hash_path(workspace_root.path());
    let folder_store = stores
        .get(&StoreKind::Folder {
            repo_id: repo_id.clone(),
        })
        .await
        .unwrap();

    let text = "the same fact at two scopes";
    let meta = WriteMeta::for_source(MemorySource::LlmAnnotated);
    let old_id = inserted(
        stores
            .store_scoped(
                &WriteScope::Repo {
                    repo_id: repo_id.clone(),
                },
                text,
                &meta,
            )
            .await
            .unwrap(),
    );
    inserted(stores.store_scoped(&WriteScope::Global, text, &meta).await.unwrap());

    let writer = writer_for(&stores);
    let res = panel_edit(
        &writer,
        PanelEditOp::SetScope {
            memory_id: old_id,
            new_scope: WriteScope::Workspace,
        },
        SCOPE_REPO,
        Some(repo_id),
    )
    .await;
    let err = res.expect_err("a covered move is refused");
    assert!(err.contains("already covered"), "got {err}");
    let row = folder_store.get_memory_row(old_id).await.unwrap();
    assert_eq!(row.map(|r| r.content).as_deref(), Some(text), "the row stays");
}

#[tokio::test]
async fn set_scope_can_narrow_a_row() {
    // Written first, the module-scope copy must not count as "covered"
    // by the repo-scope row it replaces.
    use gaviero_core::memory::scope::SCOPE_REPO;
    use gaviero_core::memory::writer::PanelEditOp;
    use gaviero_core::memory::WriteResult;

    let global = TempDir::new().unwrap();
    let workspace_root = TempDir::new().unwrap();
    let ws = single_folder_workspace(workspace_root.path().to_path_buf());
    let stores = open_registry(workspace_root.path(), &ws, global.path());
    let repo_id = hash_path(workspace_root.path());
    let folder_store = stores
        .get(&StoreKind::Folder {
            repo_id: repo_id.clone(),
        })
        .await
        .unwrap();

    let text = "parser module: errors carry spans";
    let old_id = inserted(
        stores
            .store_scoped(
                &WriteScope::Repo {
                    repo_id: repo_id.clone(),
                },
                text,
                &WriteMeta::for_source(MemorySource::LlmAnnotated),
            )
            .await
            .unwrap(),
    );

    let writer = writer_for(&stores);
    let res = panel_edit(
        &writer,
        PanelEditOp::SetScope {
            memory_id: old_id,
            new_scope: WriteScope::Module {
                repo_id: repo_id.clone(),
                module_path: "src/parser".into(),
            },
        },
        SCOPE_REPO,
        Some(repo_id),
    )
    .await;
    let new_id = match res {
        Ok(WriteResult::Inserted(n)) => n,
        other => panic!("narrowing should move the row, got {other:?}"),
    };
    assert!(folder_store.get_memory_row(old_id).await.unwrap().is_none());
    let row = folder_store.get_memory_row(new_id).await.unwrap().unwrap();
    assert_eq!((row.scope_level, row.content.as_str()), (3, text));
}

#[tokio::test]
async fn update_text_keeps_kind_and_is_restorable() {
    use gaviero_core::memory::scope::SCOPE_REPO;
    use gaviero_core::memory::writer::PanelEditOp;
    use gaviero_core::memory::{MemoryKind, RestoreOutcome, WriteResult};

    let global = TempDir::new().unwrap();
    let workspace_root = TempDir::new().unwrap();
    let ws = single_folder_workspace(workspace_root.path().to_path_buf());
    let stores = open_registry(workspace_root.path(), &ws, global.path());
    let repo_id = hash_path(workspace_root.path());
    let folder_store = stores
        .get(&StoreKind::Folder {
            repo_id: repo_id.clone(),
        })
        .await
        .unwrap();

    let meta = WriteMeta::for_source(MemorySource::LlmAnnotated).with_kind(MemoryKind::Summary);
    let old_id = inserted(
        stores
            .store_scoped(
                &WriteScope::Repo {
                    repo_id: repo_id.clone(),
                },
                "summary: the build used to take ten minutes",
                &meta,
            )
            .await
            .unwrap(),
    );

    let writer = writer_for(&stores);
    let edit = |text: &str| PanelEditOp::UpdateText {
        memory_id: old_id,
        new_text: text.to_string(),
    };
    let new_id = match panel_edit(&writer, edit("summary: builds now finish in ninety seconds"), SCOPE_REPO, Some(repo_id.clone())).await {
        Ok(WriteResult::Inserted(n)) => n,
        other => panic!("edit should write a new row, got {other:?}"),
    };
    assert_ne!(new_id, old_id, "the ack names the new row");
    let row = folder_store.get_memory_row(new_id).await.unwrap().unwrap();
    assert_eq!(row.kind, MemoryKind::Summary, "the kind is kept");
    assert_eq!(row.content, "summary: builds now finish in ninety seconds");
    assert!(folder_store.get_memory_row(old_id).await.unwrap().is_none());

    let audit = folder_store
        .recent_deletions(10)
        .await
        .unwrap()
        .into_iter()
        .find(|d| d.memory_id == old_id && d.deleted_by == "panel")
        .expect("the old text is soft-deleted");
    let restored = match folder_store.restore_deletion(audit.id).await.unwrap() {
        RestoreOutcome::Inserted { new_memory_id, .. } => new_memory_id,
        other => panic!("restore should bring the old text back, got {other:?}"),
    };
    let row = folder_store.get_memory_row(restored).await.unwrap().unwrap();
    assert_eq!(row.content, "summary: the build used to take ten minutes");
    assert_eq!(row.kind, MemoryKind::Summary);
}

#[tokio::test]
async fn update_text_is_not_absorbed_by_the_row_it_replaces() {
    // A one-character fix is a near-duplicate of the text it replaces;
    // written first, it must not deduplicate onto the old row.
    use gaviero_core::memory::scope::SCOPE_REPO;
    use gaviero_core::memory::writer::PanelEditOp;
    use gaviero_core::memory::WriteResult;

    let global = TempDir::new().unwrap();
    let workspace_root = TempDir::new().unwrap();
    let ws = single_folder_workspace(workspace_root.path().to_path_buf());
    let stores = open_registry(workspace_root.path(), &ws, global.path());
    let repo_id = hash_path(workspace_root.path());
    let folder_store = stores
        .get(&StoreKind::Folder {
            repo_id: repo_id.clone(),
        })
        .await
        .unwrap();

    let old_id = inserted(
        stores
            .store_scoped(
                &WriteScope::Repo {
                    repo_id: repo_id.clone(),
                },
                "Prefer git2 over shelling out to git",
                &WriteMeta::for_source(MemorySource::LlmAnnotated),
            )
            .await
            .unwrap(),
    );
    let writer = writer_for(&stores);
    let op = PanelEditOp::UpdateText {
        memory_id: old_id,
        new_text: "Prefer git2 over shelling out to git.".into(),
    };
    let new_id = match panel_edit(&writer, op, SCOPE_REPO, Some(repo_id)).await {
        Ok(WriteResult::Inserted(n)) => n,
        other => panic!("edit should write a new row, got {other:?}"),
    };
    assert_ne!(new_id, old_id);
    let row = folder_store.get_memory_row(new_id).await.unwrap().unwrap();
    assert_eq!(row.content, "Prefer git2 over shelling out to git.");
    assert!(folder_store.get_memory_row(old_id).await.unwrap().is_none());
}

/// Fails every embedding of a text containing `FAIL`.
struct FailingEmbedder;

#[async_trait::async_trait]
impl Embedder for FailingEmbedder {
    fn name(&self) -> &str {
        "mock"
    }
    fn dimension(&self) -> usize {
        8
    }
    async fn embed(&self, text: &str, purpose: gaviero_core::memory::EmbeddingPurpose) -> Result<Vec<f32>> {
        if text.contains("FAIL") {
            anyhow::bail!("embedder down");
        }
        TestEmbedder::with_model("mock").embed(text, purpose).await
    }
}

#[tokio::test]
async fn update_text_failure_keeps_the_old_row() {
    use gaviero_core::memory::scope::SCOPE_WORKSPACE;
    use gaviero_core::memory::writer::PanelEditOp;

    let global = TempDir::new().unwrap();
    let workspace_root = TempDir::new().unwrap();
    let ws = single_folder_workspace(workspace_root.path().to_path_buf());
    let stores = MemoryStores::open_with_paths(
        workspace_root.path(),
        &ws,
        Arc::new(FailingEmbedder),
        "mock".to_string(),
        &global.path().join("global.db"),
    )
    .expect("open registry");
    let workspace_store = stores.get(&StoreKind::Workspace).await.unwrap();

    let text = "keep this text when the edit fails";
    let old_id = inserted(
        stores
            .store_scoped(&WriteScope::Workspace, text, &WriteMeta::for_source(MemorySource::LlmAnnotated))
            .await
            .unwrap(),
    );
    let writer = writer_for(&stores);
    let op = PanelEditOp::UpdateText {
        memory_id: old_id,
        new_text: "FAIL: this text cannot be embedded".into(),
    };
    let res = panel_edit(&writer, op, SCOPE_WORKSPACE, None).await;
    assert!(res.is_err(), "the failed write is reported, got {res:?}");
    let row = workspace_store.get_memory_row(old_id).await.unwrap();
    assert_eq!(row.map(|r| r.content).as_deref(), Some(text), "the old row is untouched");
    assert!(workspace_store.recent_deletions(10).await.unwrap().is_empty());
}

// ── Deletions, restore and forget across stores (Step 5.2) ──────────

/// Workspace + one library folder, with a memory soft-deleted in the
/// library folder DB. Returns the registry, the library store kind and
/// the audit id.
async fn folder_deletion_fixture(
    global: &TempDir,
    workspace_root: &TempDir,
    library_root: &TempDir,
) -> (Arc<MemoryStores>, StoreKind, i64) {
    use gaviero_core::memory::deletions::DeletedBy;

    let ws = workspace_with_library(
        workspace_root.path().to_path_buf(),
        library_root.path().to_path_buf(),
    );
    let stores = open_registry(workspace_root.path(), &ws, global.path());
    let library = StoreKind::Folder {
        repo_id: hash_path(library_root.path()),
    };
    let library_store = stores.get(&library).await.unwrap();
    let scope = WriteScope::Repo {
        repo_id: hash_path(library_root.path()),
    };
    let id = inserted(
        stores
            .store_scoped(&scope, "library fact that was forgotten", &WriteMeta::for_source(MemorySource::LlmAnnotated))
            .await
            .unwrap(),
    );
    let audit = library_store
        .soft_delete_memory(id, DeletedBy::Panel, None, None)
        .await
        .unwrap();
    (stores, library, audit)
}

#[tokio::test]
async fn restore_reaches_a_folder_deletion() {
    use gaviero_core::memory::RestoreOutcome;

    let (global, workspace_root, library_root) =
        (TempDir::new().unwrap(), TempDir::new().unwrap(), TempDir::new().unwrap());
    let (stores, library, audit) =
        folder_deletion_fixture(&global, &workspace_root, &library_root).await;

    let listed = stores.recent_deletions_all(10).await.unwrap();
    assert_eq!(
        listed.iter().map(|(k, d)| (k.clone(), d.id)).collect::<Vec<_>>(),
        vec![(library.clone(), audit)],
        "the folder deletion is listed with its store"
    );
    // The only deletion with this id is in the folder store, so a bare id resolves.
    let (kind, id) = stores.resolve_deletion_ref(&audit.to_string()).await.unwrap();
    assert_eq!((kind.clone(), id), (library.clone(), audit));

    let writer = writer_for(&stores);
    let outcome = writer.restore_deletion(kind, id).await.unwrap();
    let new_id = match outcome {
        RestoreOutcome::Inserted { new_memory_id, .. } => new_memory_id,
        other => panic!("expected the row back, got {other:?}"),
    };
    let row = stores.get(&library).await.unwrap().get_memory_row(new_id).await.unwrap();
    assert_eq!(row.map(|r| r.content).as_deref(), Some("library fact that was forgotten"));
}

#[tokio::test]
async fn bare_id_in_two_stores_is_ambiguous() {
    use gaviero_core::memory::deletions::DeletedBy;

    let (global, workspace_root, library_root) =
        (TempDir::new().unwrap(), TempDir::new().unwrap(), TempDir::new().unwrap());
    let (stores, library, audit) =
        folder_deletion_fixture(&global, &workspace_root, &library_root).await;
    // First deletion in the workspace DB: the same audit id there.
    let workspace_store = stores.get(&StoreKind::Workspace).await.unwrap();
    let id = inserted(
        stores
            .store_scoped(&WriteScope::Workspace, "workspace fact that was forgotten", &WriteMeta::for_source(MemorySource::LlmAnnotated))
            .await
            .unwrap(),
    );
    let ws_audit = workspace_store
        .soft_delete_memory(id, DeletedBy::Panel, None, None)
        .await
        .unwrap();
    assert_eq!(ws_audit, audit, "precondition: per-store audit ids collide");

    let err = stores
        .resolve_deletion_ref(&audit.to_string())
        .await
        .expect_err("a bare id in two stores is ambiguous")
        .to_string();
    assert!(err.contains(&format!("workspace/{audit}")), "{err}");
    assert!(err.contains(&format!("{}/{audit}", library.label())), "{err}");
    let qualified = format!("{}/{audit}", library.label());
    assert_eq!(
        stores.resolve_deletion_ref(&qualified).await.unwrap(),
        (library, audit)
    );
    assert!(stores.resolve_deletion_ref("999").await.unwrap_err().to_string().contains("not found"));
}

#[tokio::test]
async fn forget_by_query_reaches_every_store() {
    use gaviero_core::memory::ForgetFilter;

    let global = TempDir::new().unwrap();
    let workspace_root = TempDir::new().unwrap();
    let library_root = TempDir::new().unwrap();
    let ws = workspace_with_library(
        workspace_root.path().to_path_buf(),
        library_root.path().to_path_buf(),
    );
    let stores = open_registry(workspace_root.path(), &ws, global.path());
    let meta = WriteMeta::for_source(MemorySource::LlmAnnotated);
    let library_scope = WriteScope::Repo {
        repo_id: hash_path(library_root.path()),
    };
    for (scope, text) in [
        (&WriteScope::Global, "zebra fact in global"),
        (&WriteScope::Workspace, "zebra fact in workspace"),
        (&library_scope, "zebra fact in the library"),
        (&library_scope, "unrelated library fact"),
    ] {
        inserted(stores.store_scoped(scope, text, &meta).await.unwrap());
    }

    let writer = writer_for(&stores);
    let report = writer
        .bulk_forget(ForgetFilter::ByQuery("zebra".into()), false, None)
        .await
        .unwrap();
    assert_eq!(report.deleted, 3, "one match per store");
    let listed = stores.recent_deletions_all(10).await.unwrap();
    let mut kinds: Vec<String> = listed.iter().map(|(k, _)| k.label()).collect();
    kinds.sort();
    let mut want = vec![
        "global".to_string(),
        "workspace".to_string(),
        format!("repo:{}", hash_path(library_root.path())),
    ];
    want.sort();
    assert_eq!(kinds, want);
}

#[tokio::test]
async fn restore_since_reaches_every_store() {
    use gaviero_core::memory::deletions::DeletedBy;
    use gaviero_core::memory::RestoreOutcome;

    let (global, workspace_root, library_root) =
        (TempDir::new().unwrap(), TempDir::new().unwrap(), TempDir::new().unwrap());
    let (stores, _library, _audit) =
        folder_deletion_fixture(&global, &workspace_root, &library_root).await;
    let id = inserted(
        stores
            .store_scoped(&WriteScope::Global, "global fact that was forgotten", &WriteMeta::for_source(MemorySource::LlmAnnotated))
            .await
            .unwrap(),
    );
    stores
        .get(&StoreKind::Global)
        .await
        .unwrap()
        .soft_delete_memory(id, DeletedBy::Panel, None, None)
        .await
        .unwrap();

    let writer = writer_for(&stores);
    let outcomes = writer.restore_deletions_since("-1 hours").await.unwrap();
    assert_eq!(outcomes.len(), 2, "one deletion in each store");
    assert!(outcomes.iter().all(|o| matches!(o, RestoreOutcome::Inserted { .. })));
    assert!(stores.recent_deletions_all(10).await.unwrap().is_empty());
}
