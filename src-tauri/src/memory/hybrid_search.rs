//! Finds logs and facts by keyword and by meaning, inside one namespace.

use std::collections::HashMap;

use rusqlite::{Connection, params};
use serde::Serialize;

use super::db::Db;
use super::{MemoryError, NamespaceId};

/// Must match `fact_vec.embedding` in the schema.
pub const DIMENSIONS: usize = 384;
pub type Embedding = [f32; DIMENSIONS];

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum HitSource {
    Log,
    Fact,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Hit {
    pub source: HitSource,
    pub id: i64,
    pub content: String,
    pub created_at: i64,
    pub score: f64,
}

/// The usual constant for reciprocal rank fusion: it keeps one first place from
/// outweighing agreement between several lists.
const RRF_K: f64 = 60.0;
const MAX_TERMS: usize = 32;
/// Every fact has some distance to every query, even about something else entirely. Only
/// facts about as close as the closest one count. Measured with `multilingual-e5-small`.
const MAX_BEHIND: f64 = 0.04;

/// Best first. `embedding` is the query's vector; without one, only keywords are used.
pub async fn search(
    db: &Db,
    ns: NamespaceId,
    query: &str,
    embedding: Option<Box<Embedding>>,
    limit: usize,
) -> Result<Vec<Hit>, MemoryError> {
    let keywords = match_expression(query);
    Ok(db
        .call(move |conn| {
            let mut lists = Vec::new();
            if let Some(keywords) = keywords {
                lists.push(ranked(
                    conn,
                    HitSource::Log,
                    "SELECT l.id FROM episodic_fts f JOIN episodic_logs l ON l.id = f.rowid
                     WHERE episodic_fts MATCH ?1 AND l.namespace_id = ?2
                     ORDER BY f.rank LIMIT ?3",
                    params![keywords, ns, limit as i64],
                )?);
                lists.push(ranked(
                    conn,
                    HitSource::Fact,
                    "SELECT s.id FROM semantic_fts f JOIN semantic_facts s ON s.id = f.rowid
                     WHERE semantic_fts MATCH ?1 AND s.namespace_id = ?2 AND s.superseded_by IS NULL
                     ORDER BY f.rank LIMIT ?3",
                    params![keywords, ns, limit as i64],
                )?);
            }
            if let Some(embedding) = embedding {
                // Superseded facts are dropped after the vector search, so ask for more.
                // For vectors of length 1, similarity is 1 - distance² / 2.
                lists.push(ranked(
                    conn,
                    HitSource::Fact,
                    "WITH near AS (
                       SELECT s.id, 1 - v.distance * v.distance / 2 AS similarity
                       FROM fact_vec v JOIN semantic_facts s ON s.id = v.fact_id
                       WHERE v.embedding MATCH ?1 AND v.k = ?3 AND v.namespace_id = ?2
                         AND s.namespace_id = ?2 AND s.superseded_by IS NULL)
                     SELECT id FROM near
                     WHERE similarity >= (SELECT max(similarity) FROM near) - ?4
                     ORDER BY similarity DESC",
                    params![to_bytes(&embedding), ns, (limit * 4) as i64, MAX_BEHIND],
                )?);
            }

            let mut scores: HashMap<(HitSource, i64), f64> = HashMap::new();
            for list in &lists {
                for (rank, key) in list.iter().enumerate() {
                    *scores.entry(*key).or_default() += 1.0 / (RRF_K + 1.0 + rank as f64);
                }
            }
            // Related facts rank below everything that matched directly.
            for key in related(conn, ns, &scores)? {
                scores.entry(key).or_insert(0.0);
            }

            let mut best: Vec<_> = scores.into_iter().collect();
            // Newer first when scores tie, so the order never depends on the hash map.
            best.sort_by(|(a, x), (b, y)| y.total_cmp(x).then(b.1.cmp(&a.1)));
            best.truncate(limit);
            best.into_iter()
                .map(|((source, id), score)| {
                    let table = match source {
                        HitSource::Log => "episodic_logs",
                        HitSource::Fact => "semantic_facts",
                    };
                    conn.query_row(
                        &format!(
                            "SELECT content, created_at FROM {table} WHERE id = ?1 AND namespace_id = ?2"
                        ),
                        params![id, ns],
                        |row| {
                            Ok(Hit {
                                source,
                                id,
                                content: row.get(0)?,
                                created_at: row.get(1)?,
                                score,
                            })
                        },
                    )
                })
                .collect()
        })
        .await?)
}

/// The form `fact_vec` stores.
pub(super) fn to_bytes(embedding: &Embedding) -> Vec<u8> {
    embedding.iter().flat_map(|v| v.to_le_bytes()).collect()
}

fn ranked(
    conn: &Connection,
    source: HitSource,
    sql: &str,
    params: impl rusqlite::Params,
) -> rusqlite::Result<Vec<(HitSource, i64)>> {
    conn.prepare(sql)?
        .query_map(params, |row| Ok((source, row.get(0)?)))?
        .collect()
}

/// Facts that share a person, place or thing with a fact that was found.
fn related(
    conn: &Connection,
    ns: NamespaceId,
    found: &HashMap<(HitSource, i64), f64>,
) -> rusqlite::Result<Vec<(HitSource, i64)>> {
    let facts: Vec<i64> = found
        .keys()
        .filter(|(source, _)| *source == HitSource::Fact)
        .map(|(_, id)| *id)
        .collect();
    ranked(
        conn,
        HitSource::Fact,
        "SELECT DISTINCT s.id
         FROM entity_edges a
         JOIN entity_edges b ON b.namespace_id = a.namespace_id
          AND (b.subject IN (a.subject, a.object) OR b.object IN (a.subject, a.object))
         JOIN semantic_facts s ON s.id = b.fact_id AND s.namespace_id = b.namespace_id
         WHERE a.namespace_id = ?1 AND s.superseded_by IS NULL
           AND a.fact_id IN (SELECT value FROM json_each(?2))",
        params![ns, serde_json::json!(facts).to_string()],
    )
}

/// Quotes each word, so nothing the user types is read as FTS5 syntax.
fn match_expression(query: &str) -> Option<String> {
    let terms: Vec<_> = query
        .split(|c: char| !c.is_alphanumeric())
        .filter(|term| !term.is_empty())
        .take(MAX_TERMS)
        .map(|term| format!("\"{term}\""))
        .collect();
    (!terms.is_empty()).then(|| terms.join(" OR "))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::memory::{NamespaceKind, create_namespace, log_task};
    use crate::security::redactor::redact;

    fn axis(i: usize) -> Box<Embedding> {
        let mut v = Box::new([0.0; DIMENSIONS]);
        v[i] = 1.0;
        v
    }

    async fn fact(db: &Db, ns: NamespaceId, content: &str, embedding: Option<usize>) -> i64 {
        let content = content.to_owned();
        db.call(move |c| {
            c.execute(
                "INSERT INTO semantic_facts (namespace_id, kind, content, created_at)
                 VALUES (?1, 'fact', ?2, 0)",
                params![ns, content],
            )?;
            let id = c.last_insert_rowid();
            if let Some(i) = embedding {
                let bytes = to_bytes(&axis(i));
                c.execute(
                    "INSERT INTO fact_vec (fact_id, namespace_id, embedding) VALUES (?1, ?2, ?3)",
                    params![id, ns, bytes],
                )?;
            }
            Ok(id)
        })
        .await
        .unwrap()
    }

    async fn edge(
        db: &Db,
        ns: NamespaceId,
        subject: &'static str,
        object: &'static str,
        fact: i64,
    ) {
        db.call(move |c| {
            c.execute(
                "INSERT INTO entity_edges (namespace_id, subject, predicate, object, fact_id)
                 VALUES (?1, ?2, 'knows', ?3, ?4)",
                params![ns, subject, object, fact],
            )
        })
        .await
        .unwrap();
    }

    fn ids(hits: &[Hit]) -> Vec<i64> {
        hits.iter().map(|hit| hit.id).collect()
    }

    async fn two_namespaces() -> (Db, NamespaceId, NamespaceId) {
        let db = Db::in_memory().unwrap();
        let a = create_namespace(&db, "A", NamespaceKind::Project)
            .await
            .unwrap();
        let b = create_namespace(&db, "B", NamespaceKind::Business)
            .await
            .unwrap();
        (db, a.id, b.id)
    }

    /// The Phase 2 gate: identical data in both namespaces, reached by every route.
    #[tokio::test]
    async fn one_namespace_never_sees_another() {
        let (db, a, b) = two_namespaces().await;
        for ns in [a, b] {
            let who = if ns == a { "alpha" } else { "beta" };
            log_task(&db, ns, redact(&format!("launch plan {who}")).text)
                .await
                .unwrap();
            let near = fact(&db, ns, &format!("launch date {who}"), Some(0)).await;
            let linked = fact(&db, ns, &format!("Lan owns it {who}"), None).await;
            edge(&db, ns, "Launch", "Lan", near).await;
            edge(&db, ns, "Lan", "Team", linked).await;
        }
        for (ns, own, other) in [(a, "alpha", "beta"), (b, "beta", "alpha")] {
            for query in ["launch", "alpha beta", "Lan", "\" OR namespace_id:*", ""] {
                let hits = search(&db, ns, query, Some(axis(0)), 50).await.unwrap();
                assert!(
                    hits.iter().all(|h| h.content.contains(own)),
                    "{query}: {hits:?}"
                );
                assert!(!hits.iter().any(|h| h.content.contains(other)));
            }
            // Log, fact, and the fact linked to it.
            assert_eq!(search(&db, ns, "launch", None, 50).await.unwrap().len(), 3);
        }
    }

    /// Another namespace's closer matches must not use up the result limit either.
    #[tokio::test]
    async fn another_namespace_cannot_crowd_out_results() {
        let (db, a, b) = two_namespaces().await;
        for i in 0..50 {
            fact(&db, b, &format!("invoice invoice invoice {i}"), Some(0)).await;
        }
        let own = fact(&db, a, "one invoice among many other words here", Some(1)).await;
        assert_eq!(
            ids(&search(&db, a, "invoice", None, 1).await.unwrap()),
            [own]
        );
        assert_eq!(
            ids(&search(&db, a, "", Some(axis(0)), 1).await.unwrap()),
            [own]
        );
    }

    #[tokio::test]
    async fn the_database_refuses_links_between_namespaces() {
        let (db, a, b) = two_namespaces().await;
        let id = fact(&db, a, "x", None).await;
        let result = db
            .call(move |c| {
                c.execute(
                    "INSERT INTO entity_edges (namespace_id, subject, predicate, object, fact_id)
                     VALUES (?1, 's', 'p', 'o', ?2)",
                    params![b, id],
                )
            })
            .await;
        assert!(result.is_err());
        let moved = db
            .call(move |c| c.execute("UPDATE semantic_facts SET namespace_id = ?1", [b]))
            .await;
        assert!(moved.is_err());
    }

    #[tokio::test]
    async fn agreement_between_searches_ranks_first_and_replaced_facts_are_hidden() {
        let (db, a, _) = two_namespaces().await;
        let both = fact(&db, a, "deploy on Friday", Some(0)).await;
        let words = fact(&db, a, "deploy deploy", None).await;
        let old = fact(&db, a, "deploy on Monday", Some(0)).await;
        db.call(move |c| {
            c.execute(
                "UPDATE semantic_facts SET superseded_by = ?1 WHERE id = ?2",
                [both, old],
            )
        })
        .await
        .unwrap();
        let hits = search(&db, a, "deploy", Some(axis(0)), 10).await.unwrap();
        assert_eq!(ids(&hits), [both, words]);
    }

    #[tokio::test]
    async fn vietnamese_matches_without_accents() {
        let (db, a, _) = two_namespaces().await;
        log_task(&db, a, redact("Hợp đồng thuê văn phòng").text)
            .await
            .unwrap();
        assert_eq!(search(&db, a, "van phong", None, 5).await.unwrap().len(), 1);
    }
}
