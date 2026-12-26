//! Which of two memories that say nearly the same stays.
//!
//! One order for the clean-up pass and for automatic injection: a memory the
//! user wrote beats one an agent wrote, then a memory with its trust intact
//! beats a demoted one (`memory_flag`, a rejected turn), then the newer one
//! wins. The write path (`store::write`) follows the same order by hand: the
//! text being written is the newest.

use std::cmp::Ordering;
use std::collections::{HashMap, HashSet};

use super::scoring::{MemoryKey, ScoredMemory};
use super::store::cosine_similarity;
use super::trust_defaults::{MemorySource, is_demoted, is_user_written};

/// Cosine from which two memories of one type count as statements about the
/// same thing at injection. Measured on 134 real memories with the nomic
/// embedder (2026-12-26): corrections sit at 0.89 and above, different facts
/// of one type at 0.88 and below. `eval/near_duplicates.jsonl` holds such
/// pairs; measure again when the default embedder changes.
pub const SAME_FACT_THRESHOLD: f32 = 0.89;

/// What decides between two near-duplicates.
#[derive(Debug, Clone, Copy)]
pub struct Standing<'a> {
    pub id: i64,
    pub created_at: &'a str,
    pub source: MemorySource,
    pub trust: f32,
}

impl Standing<'_> {
    fn rank(&self) -> (bool, bool, &str, i64) {
        (
            is_user_written(self.source),
            !is_demoted(self.source, self.trust),
            self.created_at,
            self.id,
        )
    }

    /// `Greater` when `self` stays and `other` goes.
    pub fn cmp_to(&self, other: &Standing<'_>) -> Ordering {
        self.rank().cmp(&other.rank())
    }
}

/// Rows that a near-duplicate among `rows` makes outdated. User-written rows
/// never are, and a row without an embedding is left alone.
pub fn outdated(
    rows: &[&ScoredMemory],
    embeddings: &HashMap<MemoryKey, Vec<f32>>,
) -> HashSet<MemoryKey> {
    fn standing(m: &ScoredMemory) -> Standing<'_> {
        Standing { id: m.id, created_at: &m.created_at, source: m.source, trust: m.trust_score }
    }
    let mut out = HashSet::new();
    for old in rows.iter().filter(|m| !is_user_written(m.source)) {
        let Some(a) = embeddings.get(&old.memory_key()) else { continue };
        let beaten = rows.iter().any(|new| {
            new.memory_type == old.memory_type
                && standing(new).cmp_to(&standing(old)) == Ordering::Greater
                && embeddings
                    .get(&new.memory_key())
                    .is_some_and(|b| cosine_similarity(a, b) >= SAME_FACT_THRESHOLD)
        });
        if beaten {
            out.insert(old.memory_key());
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::memory::kind::MemoryKind;
    use crate::memory::scope::{MemoryType, SCOPE_WORKSPACE, Trust};

    fn row(id: i64, created_at: &str, source: MemorySource) -> ScoredMemory {
        ScoredMemory {
            id,
            content: format!("row {id}"),
            content_hash: format!("hash-{id}"),
            scope_level: SCOPE_WORKSPACE,
            scope_path: "workspace".into(),
            repo_id: None,
            module_path: None,
            memory_type: MemoryType::Decision,
            trust: Trust::Medium,
            importance: 0.8,
            access_count: 0,
            created_at: created_at.into(),
            updated_at: created_at.into(),
            accessed_at: None,
            tag: None,
            namespace: "ws".into(),
            key: format!("k{id}"),
            source,
            trust_score: source.default_trust(),
            kind: MemoryKind::Record,
            raw_similarity: 0.9,
            final_score: 0.9,
            rerank_score: None,
        }
    }

    const OLD: &str = "2026-08-20 10:00:00";
    const NEW: &str = "2026-08-21 09:00:00";

    /// Ids dropped when every row has the same embedding.
    fn dropped(rows: &[ScoredMemory]) -> Vec<i64> {
        let same = rows.iter().map(|m| (m.memory_key(), vec![1.0, 0.0])).collect();
        dropped_with(rows, &same)
    }

    fn dropped_with(rows: &[ScoredMemory], embeddings: &HashMap<MemoryKey, Vec<f32>>) -> Vec<i64> {
        let rows: Vec<&ScoredMemory> = rows.iter().collect();
        let mut ids: Vec<i64> = outdated(&rows, embeddings).into_iter().map(|k| k.2).collect();
        ids.sort_unstable();
        ids
    }

    #[test]
    fn the_newest_of_several_near_duplicates_stays() {
        let agent = MemorySource::LlmAnnotated;
        // Ids of different stores do not follow the clock: the date decides.
        assert_eq!(dropped(&[row(9, OLD, agent), row(2, NEW, agent)]), [9]);
        assert_eq!(dropped(&[row(1, OLD, agent), row(2, OLD, agent)]), [1], "same second");
        assert_eq!(
            dropped(&[row(1, "2026-08-19 08:00:00", agent), row(2, OLD, agent), row(3, NEW, agent)]),
            [1, 2]
        );
    }

    #[test]
    fn a_user_memory_is_never_dropped() {
        let (user, agent) = (MemorySource::UserRemember, MemorySource::LlmAnnotated);
        assert_eq!(dropped(&[row(1, OLD, user), row(2, NEW, agent)]), [2]);
        assert_eq!(dropped(&[row(1, OLD, user), row(2, NEW, user)]), [0i64; 0]);
    }

    #[test]
    fn a_demoted_memory_does_not_outdate_an_older_one() {
        let agent = MemorySource::LlmAnnotated;
        let mut flagged = row(2, NEW, agent);
        flagged.trust_score = 0.35;
        assert_eq!(dropped(&[row(1, OLD, agent), flagged]), [2]);
    }

    #[test]
    fn different_types_and_different_facts_stay() {
        let agent = MemorySource::LlmAnnotated;
        let mut gotcha = row(2, NEW, agent);
        gotcha.memory_type = MemoryType::Gotcha;
        assert_eq!(dropped(&[row(1, OLD, agent), gotcha]), [0i64; 0]);

        let rows = [row(1, OLD, agent), row(2, NEW, agent)];
        let with_cosine = |cos: f32| {
            HashMap::from([
                (rows[0].memory_key(), vec![1.0, 0.0]),
                (rows[1].memory_key(), vec![cos, (1.0 - cos * cos).sqrt()]),
            ])
        };
        assert_eq!(dropped_with(&rows, &with_cosine(0.88)), [0i64; 0]);
        assert_eq!(dropped_with(&rows, &with_cosine(0.90)), [1]);
        assert_eq!(dropped_with(&rows, &HashMap::new()), [0i64; 0], "no embeddings");
    }
}
