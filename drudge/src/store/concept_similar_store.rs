//! C-CONCEPT-SIMILAR1: the reads and the one write behind the `similar` edges, once per route.
//! The rule lives in `crate::concept_similar`; here the concepts and their note counts are read
//! (the same two reads `/repairs/concept-variants` uses) and the `similar` edge set is replaced
//! by the result. Derived data only: nothing is ever written to the vault.

use std::collections::HashMap;

use anyhow::{Context, Result};

use super::Store;
use super::vector_route::VectorRoute;
use crate::concept_similar::{SIMILAR_KIND, parent_candidates, similar_links};
use crate::concept_variants::CONCEPT_PREFIX;

impl Store {
    /// Recompute every `similar` edge from the concepts as they stand and make the stored set
    /// equal to it, in one pg transaction (Surreal: batches that converge on the same set, a
    /// rerun changes nothing). Returns the number of links.
    ///
    /// # Errors
    /// A read or the write failed.
    pub async fn rebuild_concept_similar(&self) -> Result<usize> {
        let concepts = self.concept_variant_nodes().await?;
        let pairs = self
            .concept_variant_about(&parent_candidates(&concepts))
            .await?;
        let mut notes: HashMap<String, usize> = HashMap::new();
        for (slug, _) in pairs {
            *notes.entry(slug).or_default() += 1;
        }
        let ids: Vec<(String, String)> = similar_links(&concepts, &notes)
            .into_iter()
            .map(|(c, p)| {
                (
                    format!("{CONCEPT_PREFIX}{c}"),
                    format!("{CONCEPT_PREFIX}{p}"),
                )
            })
            .collect();
        match &self.vector_route {
            VectorRoute::Pgvector => self.replace_similar_pg(&ids).await?,
            VectorRoute::Surreal(client) => {
                client.replace_edges_of_kind(SIMILAR_KIND, &ids).await?;
            }
        }
        Ok(ids.len())
    }

    async fn replace_similar_pg(&self, links: &[(String, String)]) -> Result<()> {
        let srcs: Vec<&str> = links.iter().map(|(s, _)| s.as_str()).collect();
        let dsts: Vec<&str> = links.iter().map(|(_, d)| d.as_str()).collect();
        let mut conn = self.db().await?;
        let tx = conn
            .transaction()
            .await
            .context("begin similar replace transaction")?;
        // Only the difference is written: a link that stays keeps its row, so a sync that changes
        // nothing leaves no dead tuples behind (a whole delete+insert rewrote ~3,800 rows a sync).
        tx.execute(
            "DELETE FROM edge e WHERE e.kind = $3 AND NOT EXISTS (
                 SELECT 1 FROM unnest($1::text[], $2::text[]) AS t(s, d)
                 WHERE t.s = e.src AND t.d = e.dst);",
            &[&srcs, &dsts, &SIMILAR_KIND],
        )
        .await
        .context("drop stale similar edges")?;
        tx.execute(
            "INSERT INTO edge (src, dst, kind)
             SELECT s, d, $3 FROM unnest($1::text[], $2::text[]) AS t(s, d)
             WHERE NOT EXISTS (
                 SELECT 1 FROM edge e WHERE e.src = t.s AND e.dst = t.d AND e.kind = $3)
             ON CONFLICT DO NOTHING;",
            &[&srcs, &dsts, &SIMILAR_KIND],
        )
        .await
        .context("write similar edges")?;
        tx.commit().await.context("commit similar edges")
    }
}
