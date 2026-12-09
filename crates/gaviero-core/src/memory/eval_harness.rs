//! Retrieval eval on the production chat path, on throwaway stores.
//!
//! [`run_harness`] opens a temp workspace (its own global DB included),
//! seeds it from a fixture, and runs every case through
//! [`retrieve_for_chat_with_reranker`] with gaviero's built-in settings —
//! the same engine, filters and reranker a chat turn uses. The report is
//! [`build_report_with_pools`] over the injected items.
//!
//! Seeding:
//! - One repo-scope row per gold `File` ref, read from `source_root`:
//!   `File <path>`, the file's leading doc comment, `Symbols: a, b, …`.
//! - Every `{"seed": …}` line of the fixture ([`EvalSeed`]), then its
//!   `superseded_by` and `deleted` marks.
//!
//! The harness writes straight to its temp stores; no writer task runs on
//! them. Used by `gaviero-cli --eval-fixture` and
//! `tests/memory_eval_harness.rs`.

use std::collections::{BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use std::str::FromStr;
use std::sync::Arc;

use anyhow::{Context, Result, anyhow, bail};

use super::deletions::DeletedBy;
use super::eval::{
    EvalCase, EvalReport, EvalSeed, GoldRef, build_report_with_pools, load_fixture, load_seeds,
};
use super::kind::MemoryKind;
use super::reranker::{RerankConfig, Reranker, build_reranker};
use super::retrieval::{ChatInjectionConfig, RetrievalConfig, retrieve_for_chat_with_reranker};
use super::scope::{MemoryScope, MemoryType, StoreKind, StoreResult, WriteMeta, WriteScope};
use super::stores::MemoryStores;
use super::trust_defaults::MemorySource;
use crate::workspace::{Workspace, settings};

/// Embedder the harness seeds and queries with (the built-in default).
pub const HARNESS_EMBEDDER: &str = "nomic";

/// Characters of a file's leading doc comment kept in its seed row.
pub const LEADING_DOC_CHARS: usize = 480;

/// Configs the harness retrieves with.
pub struct HarnessConfig {
    pub chat: ChatInjectionConfig,
    pub retrieval: RetrievalConfig,
    pub rerank: RerankConfig,
    pub reranker: Option<Arc<dyn Reranker>>,
}

impl HarnessConfig {
    /// gaviero's built-in settings (no user, workspace or folder layer),
    /// with two cuts that act after ranking lifted so the report measures
    /// the ranking: `max_items = 10` and a token budget of 1 000 000.
    /// Blocking when the reranker is enabled (ONNX load).
    pub fn builtin() -> Result<Self> {
        let empty = tempfile::tempdir().context("creating the settings temp dir")?;
        let root = empty.path();
        let ws = Workspace::single_folder(root.to_path_buf()).without_user_settings();
        let mut chat = ws.resolve_chat_injection_config(Some(root));
        chat.max_items = 10;
        chat.token_budget = 1_000_000;
        let retrieval = ws.resolve_retrieval_config(Some(root));
        let rerank = ws.resolve_rerank_config(Some(root));
        let reranker = if rerank.enabled {
            let name = ws
                .resolve_setting(settings::MEMORY_RERANKER_MODEL, Some(root))
                .as_str()
                .unwrap_or("none")
                .to_string();
            build_reranker(&name, rerank.threads)
                .with_context(|| format!("loading reranker `{name}`"))?
        } else {
            None
        };
        Ok(Self {
            chat,
            retrieval,
            rerank,
            reranker,
        })
    }
}

/// Run `fixture` (cases + seeds) on fresh temp stores. `source_root` is
/// where gold `File` paths are read from.
pub async fn run_harness(fixture: &Path, source_root: &Path) -> Result<EvalReport> {
    let cases = load_fixture(fixture)?;
    let seeds = load_seeds(fixture)?;
    let cfg = tokio::task::spawn_blocking(HarnessConfig::builtin)
        .await
        .context("harness config task")??;
    run_harness_cases(&cases, &seeds, source_root, &cfg).await
}

/// [`run_harness`] on already-loaded cases, seeds and configs.
pub async fn run_harness_cases(
    cases: &[EvalCase],
    seeds: &[EvalSeed],
    source_root: &Path,
    cfg: &HarnessConfig,
) -> Result<EvalReport> {
    let (_dir, ws, stores) = open_temp_stores().await?;
    let repo_id = super::repo_id::repo_id_for_folder(&ws);

    seed_files(&stores, &repo_id, cases, source_root).await?;
    seed_rows(&stores, &repo_id, seeds).await?;

    let scope = MemoryScope::from_context(&ws, Some(&ws), None, None);
    let mut pools = Vec::with_capacity(cases.len());
    for case in cases {
        let injection = retrieve_for_chat_with_reranker(
            &stores,
            &scope,
            &case.query,
            &cfg.chat,
            &cfg.retrieval,
            cfg.reranker.as_deref(),
            Some(&cfg.rerank),
        )
        .await
        .with_context(|| format!("retrieving case {}", case.id))?;
        pools.push(injection.map(|i| i.items).unwrap_or_default());
    }
    Ok(build_report_with_pools(cases, &pools))
}

/// A temp dir holding `ws/` (a single-folder workspace) and
/// `global/memory.db`. The dir is removed when the guard drops.
async fn open_temp_stores() -> Result<(tempfile::TempDir, PathBuf, Arc<MemoryStores>)> {
    tokio::task::spawn_blocking(|| -> Result<_> {
        let dir = tempfile::tempdir().context("creating the eval temp dir")?;
        let ws = dir.path().join("ws");
        std::fs::create_dir_all(&ws)?;
        let ws = ws.canonicalize()?;
        let global = dir.path().join("global").join("memory.db");
        let embedder = super::build_embedder_by_name(HARNESS_EMBEDDER)?;
        let workspace = Workspace::single_folder(ws.clone()).without_user_settings();
        let stores = MemoryStores::open_with_paths(
            &ws,
            &workspace,
            embedder,
            HARNESS_EMBEDDER.to_string(),
            &global,
        )?;
        Ok((dir, ws, stores))
    })
    .await
    .context("eval store open task")?
}

/// One repo-scope row per distinct gold_must `File` path that exists
/// under `source_root` and has an extension.
async fn seed_files(
    stores: &Arc<MemoryStores>,
    repo_id: &str,
    cases: &[EvalCase],
    source_root: &Path,
) -> Result<()> {
    let paths: BTreeSet<&str> = cases
        .iter()
        .flat_map(|c| c.gold_must.iter())
        .filter_map(|r| match r {
            GoldRef::File(p) if !p.ends_with('/') => Some(p.as_str()),
            _ => None,
        })
        .collect();
    let scope = WriteScope::Repo {
        repo_id: repo_id.to_string(),
    };
    let meta = WriteMeta::for_source(MemorySource::UserRemember).with_importance(0.8);
    let mut missing = Vec::new();
    for rel in paths {
        let Some(content) = file_seed_content(source_root, rel) else {
            missing.push(rel);
            continue;
        };
        stores
            .store_scoped(&scope, &content, &meta)
            .await
            .with_context(|| format!("seeding file row {rel}"))?;
    }
    if !missing.is_empty() {
        tracing::warn!(
            target: "memory_eval",
            count = missing.len(),
            paths = ?missing,
            "gold File paths not seeded (missing, unreadable or no extension)"
        );
    }
    Ok(())
}

/// `File <rel>\n<leading doc>\nSymbols: …\n`, or `None` when the file is
/// missing, unreadable or has no extension.
fn file_seed_content(source_root: &Path, rel: &str) -> Option<String> {
    let abs = source_root.join(rel);
    let ext = abs.extension().and_then(|e| e.to_str())?.to_string();
    let source = std::fs::read_to_string(&abs).ok()?;
    let doc = extract_leading_doc(&source, LEADING_DOC_CHARS);
    let symbols: Vec<String> = crate::repo_map::builder::extract_symbols(&ext, &source)
        .into_iter()
        .map(|s| s.name)
        .collect();
    let mut content = format!("File {rel}\n");
    if !doc.is_empty() {
        content.push_str(&doc);
        content.push('\n');
    }
    if !symbols.is_empty() {
        content.push_str("Symbols: ");
        content.push_str(&symbols.join(", "));
        content.push('\n');
    }
    Some(content)
}

/// Write the fixture's seed rows, then apply `superseded_by` and `deleted`.
async fn seed_rows(stores: &Arc<MemoryStores>, repo_id: &str, seeds: &[EvalSeed]) -> Result<()> {
    let mut by_tag: HashMap<&str, (StoreKind, i64)> = HashMap::new();
    for seed in seeds {
        let scope = match seed.scope.as_str() {
            "global" => WriteScope::Global,
            "workspace" => WriteScope::Workspace,
            "" | "repo" => WriteScope::Repo {
                repo_id: repo_id.to_string(),
            },
            other => bail!("seed {}: unknown scope `{other}`", seed.tag),
        };
        let kind = match seed.kind.as_deref() {
            Some(name) => MemoryKind::from_str(name).map_err(|e| anyhow!("seed {}: {e}", seed.tag))?,
            None => MemoryKind::Record,
        };
        let mut meta = WriteMeta::for_source(MemorySource::UserRemember)
            .with_tag(seed.tag.clone())
            .with_kind(kind);
        if let Some(name) = seed.memory_type.as_deref() {
            let memory_type = MemoryType::parse_str(name);
            if memory_type.as_str() != name {
                bail!("seed {}: unknown memory_type `{name}`", seed.tag);
            }
            meta = meta.with_type(memory_type);
        }
        let id = match stores.store_scoped(&scope, &seed.content, &meta).await? {
            StoreResult::Inserted(id) | StoreResult::Deduplicated(id) => id,
            StoreResult::AlreadyCovered => {
                bail!("seed {}: already covered at a broader scope", seed.tag)
            }
        };
        if by_tag.insert(&seed.tag, (scope.target_store(), id)).is_some() {
            bail!("seed tag `{}` is used twice", seed.tag);
        }
    }
    for seed in seeds {
        let (store_kind, id) = by_tag[seed.tag.as_str()].clone();
        let store = stores.get(&store_kind).await?;
        if let Some(new_tag) = seed.superseded_by.as_deref() {
            let (new_kind, new_id) = by_tag
                .get(new_tag)
                .cloned()
                .ok_or_else(|| anyhow!("seed {}: superseded_by unknown tag `{new_tag}`", seed.tag))?;
            if new_kind != store_kind {
                bail!("seed {}: superseded_by `{new_tag}` lives in another store", seed.tag);
            }
            store.supersede_memory(id, new_id).await?;
        }
        if seed.deleted {
            store
                .soft_delete_memory(id, DeletedBy::UserCommand, Some("eval seed"), None)
                .await?;
        }
    }
    Ok(())
}

/// The leading `//!` (or `///`) doc block of a source file, at most
/// `max_chars` characters (cut on a char boundary).
pub fn extract_leading_doc(source: &str, max_chars: usize) -> String {
    let mut out = String::new();
    for line in source.lines() {
        let trimmed = line.trim_start();
        if let Some(rest) = trimmed.strip_prefix("//!") {
            out.push_str(rest.trim_start());
            out.push(' ');
        } else if let Some(rest) = trimmed.strip_prefix("///") {
            out.push_str(rest.trim_start());
            out.push(' ');
        } else if trimmed.is_empty() && out.is_empty() {
            // Skip blank header lines before the doc starts.
            continue;
        } else {
            break;
        }
        if out.len() >= max_chars {
            break;
        }
    }
    if out.len() > max_chars {
        let mut cut = max_chars;
        while !out.is_char_boundary(cut) {
            cut -= 1;
        }
        out.truncate(cut);
    }
    out.trim().to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write_fixture(body: &str) -> (tempfile::TempDir, PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("f.jsonl");
        std::fs::write(&path, body).unwrap();
        (dir, path)
    }

    const FIXTURE: &str = r#"# header
{"seed": {"tag": "a", "content": "alpha"}}
{"id": "c1", "query": "what is alpha", "gold_must": [{"kind": "memory_tag", "value": "a"}]}

{"seed": {"tag": "b", "content": "beta", "scope": "global", "kind": "summary", "memory_type": "decision", "superseded_by": "a", "deleted": true}}
"#;

    #[test]
    fn seed_lines_are_skipped_by_load_fixture() {
        let (_d, path) = write_fixture(FIXTURE);
        let cases = load_fixture(&path).unwrap();
        assert_eq!(cases.len(), 1);
        assert_eq!(cases[0].id, "c1");
    }

    #[test]
    fn load_seeds_reads_defaults() {
        let (_d, path) = write_fixture(FIXTURE);
        let seeds = load_seeds(&path).unwrap();
        assert_eq!(seeds.len(), 2);
        let a = &seeds[0];
        assert_eq!((a.tag.as_str(), a.content.as_str(), a.scope.as_str()), ("a", "alpha", ""));
        assert!(a.kind.is_none() && a.memory_type.is_none() && a.superseded_by.is_none());
        assert!(!a.deleted);
        let b = &seeds[1];
        assert_eq!(b.scope, "global");
        assert_eq!(b.kind.as_deref(), Some("summary"));
        assert_eq!(b.memory_type.as_deref(), Some("decision"));
        assert_eq!(b.superseded_by.as_deref(), Some("a"));
        assert!(b.deleted);
    }

    #[test]
    fn leading_doc_is_trimmed_to_limit() {
        let src = "\n//! héllo wörld\n//! second line\nfn main() {}\n";
        assert_eq!(extract_leading_doc(src, 480), "héllo wörld second line");
        let cut = extract_leading_doc(src, 2);
        assert!(cut.len() <= 2, "{cut:?}");
        assert_eq!(extract_leading_doc("fn main() {}\n", 480), "");
    }
}
