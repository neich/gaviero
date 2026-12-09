//! A folder's memory identity (`repo_id`).
//!
//! The id used to be [`hash_path`] of the folder's local path, so a project
//! synced between machines (or moved) got a different id on each path and
//! every machine saw only the memories it wrote itself. The id now lives in
//! `<folder>/.gaviero/repo-id`, beside the DB it keys, so it travels with the
//! folder. A folder without the file keeps the path hash.
//!
//! [`settle_repo_ids`] runs while the stores open: it pins the id of every
//! folder that has a memory DB and moves rows written under the folder's other
//! ids (other paths, other machines, older builds) to it, after a one-time
//! backup outside the folder.

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Context, Result};
use rusqlite::Connection;

use super::scope::hash_path;

/// `<folder>/.gaviero/repo-id`.
pub fn repo_id_path(folder: &Path) -> PathBuf {
    folder.join(".gaviero").join("repo-id")
}

/// The folder's memory `repo_id`: the content of `<folder>/.gaviero/repo-id`
/// when it is a valid id (12 lowercase hex characters), else the path hash.
pub fn repo_id_for_folder(folder: &Path) -> String {
    read_id_file(folder).unwrap_or_else(|| hash_path(folder))
}

/// Exactly 12 characters of `0-9a-f` — the shape [`hash_path`] produces.
fn is_valid_id(id: &str) -> bool {
    id.len() == 12 && id.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

fn read_id_file(folder: &Path) -> Option<String> {
    let text = std::fs::read_to_string(repo_id_path(folder)).ok()?;
    let id = text.trim();
    is_valid_id(id).then(|| id.to_string())
}

/// Pin each folder's id and move its stray rows to it. Never fails: a folder
/// that cannot be settled keeps its current id and is retried at the next
/// open.
///
/// `folders` in workspace order; `backup_dir` is where the one-time backup of
/// a DB goes before its first re-key (machine-local, never inside a folder).
pub(crate) fn settle_repo_ids(folders: &[PathBuf], backup_dir: &Path) {
    let mut used: HashSet<String> = HashSet::new();
    for (i, folder) in folders.iter().enumerate() {
        let foreign: HashSet<String> = folders
            .iter()
            .enumerate()
            .filter(|(j, _)| *j != i)
            .flat_map(|(_, other)| {
                let mut ids = vec![hash_path(other)];
                ids.extend(read_id_file(other));
                ids
            })
            .collect();
        match settle_one(folder, &foreign, &used, backup_dir) {
            Ok(Some(id)) => {
                used.insert(id);
            }
            Ok(None) => {}
            Err(e) => tracing::warn!(
                target: "memory_repo_id",
                folder = %folder.display(),
                error = %format!("{e:#}"),
                "could not settle the folder's memory id; it keeps its current id"
            ),
        }
    }
}

/// Settle one folder. `Ok(None)` when it has no DB or no id to pin.
fn settle_one(
    folder: &Path,
    foreign: &HashSet<String>,
    used: &HashSet<String>,
    backup_dir: &Path,
) -> Result<Option<String>> {
    let db = folder.join(".gaviero").join("memory.db");
    if !db.is_file() {
        return Ok(None);
    }
    let mut conn =
        Connection::open(&db).with_context(|| format!("opening {}", db.display()))?;
    conn.busy_timeout(Duration::from_secs(5))?;

    let counts = id_counts(&conn)?;
    let file_id = read_id_file(folder);
    let mut id = match &file_id {
        Some(id) => id.clone(),
        None => {
            // The most frequent id that belongs to no other folder; ties go
            // to the smallest, so every machine picks the same one.
            let majority = counts
                .iter()
                .filter(|(rid, _)| !foreign.contains(rid))
                .max_by(|a, b| a.1.cmp(&b.1).then_with(|| b.0.cmp(&a.0)));
            match majority {
                Some((rid, _)) => rid.clone(),
                None => return Ok(None),
            }
        }
    };
    // A `.gaviero` copied from another folder of this workspace carries that
    // folder's id: this one falls back to its own path hash.
    if used.contains(&id) {
        id = hash_path(folder);
    }
    if file_id.as_deref() != Some(id.as_str()) {
        crate::turn_capture::store::atomic_write(&repo_id_path(folder), format!("{id}\n").as_bytes())
            .context("writing .gaviero/repo-id")?;
    }

    let strays: Vec<&String> = counts
        .iter()
        .map(|(rid, _)| rid)
        .filter(|rid| **rid != id && !foreign.contains(*rid))
        .collect();
    if strays.is_empty() {
        return Ok(Some(id));
    }

    let backup = backup_dir.join(format!("{id}.db"));
    if !backup.exists()
        && let Err(e) = make_backup(&conn, backup_dir, &backup)
    {
        tracing::warn!(
            target: "memory_repo_id",
            folder = %folder.display(),
            backup = %backup.display(),
            error = %format!("{e:#}"),
            "backup failed; memories under other ids of this folder were not moved"
        );
        return Ok(Some(id));
    }

    let tx = conn.transaction()?;
    let mut moved = 0usize;
    for old in &strays {
        let old_prefix = format!("repo:{old}");
        let new_prefix = format!("repo:{id}");
        moved += tx.execute(
            "UPDATE memories
                SET repo_id = ?1,
                    scope_path = CASE
                        WHEN substr(scope_path, 1, length(?3)) = ?3
                        THEN ?4 || substr(scope_path, length(?3) + 1)
                        ELSE scope_path
                    END
              WHERE repo_id = ?2
                AND scope_level IN (2, 3, 4)
                AND memory_kind <> 'history'",
            rusqlite::params![id, old, old_prefix, new_prefix],
        )?;
    }
    tx.commit()?;
    tracing::info!(
        target: "memory_repo_id",
        folder = %folder.display(),
        repo_id = %id,
        moved,
        from = ?strays,
        "moved memories written under other ids of this folder"
    );
    Ok(Some(id))
}

/// Rows per valid `repo_id` at repo and module scope, History left out.
fn id_counts(conn: &Connection) -> Result<Vec<(String, i64)>> {
    let mut stmt = conn.prepare(
        "SELECT repo_id, COUNT(*) FROM memories
          WHERE scope_level IN (2, 3)
            AND memory_kind <> 'history'
            AND repo_id IS NOT NULL
          GROUP BY repo_id",
    )?;
    let rows = stmt
        .query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?)))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(rows.into_iter().filter(|(rid, _)| is_valid_id(rid)).collect())
}

/// `VACUUM INTO` a sibling `.partial` file, renamed into place only once
/// complete, so an interrupted backup is never taken for a finished one.
fn make_backup(conn: &Connection, backup_dir: &Path, backup: &Path) -> Result<()> {
    std::fs::create_dir_all(backup_dir)
        .with_context(|| format!("creating {}", backup_dir.display()))?;
    let partial = backup.with_extension("db.partial");
    let _ = std::fs::remove_file(&partial);
    conn.execute(
        "VACUUM INTO ?1",
        rusqlite::params![partial.to_string_lossy().as_ref()],
    )
    .with_context(|| format!("VACUUM INTO {}", partial.display()))?;
    std::fs::rename(&partial, backup)
        .with_context(|| format!("renaming {} into place", partial.display()))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write_id(folder: &Path, text: &str) {
        let path = repo_id_path(folder);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, text).unwrap();
    }

    #[test]
    fn id_file_wins_over_path_hash() {
        let dir = tempfile::TempDir::new().unwrap();
        assert_eq!(repo_id_for_folder(dir.path()), hash_path(dir.path()));
        write_id(dir.path(), "0b7d245998c0\n");
        assert_eq!(repo_id_for_folder(dir.path()), "0b7d245998c0");
    }

    #[test]
    fn malformed_id_file_falls_back_to_path_hash() {
        let dir = tempfile::TempDir::new().unwrap();
        for bad in ["", "0b7d245998c", "0B7D245998C0", "0b7d245998cg", "0b7d245998c0a"] {
            write_id(dir.path(), bad);
            assert_eq!(repo_id_for_folder(dir.path()), hash_path(dir.path()), "{bad:?}");
        }
    }
}
