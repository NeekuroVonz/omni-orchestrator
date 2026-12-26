//! What the observer may watch, what it saw, and the sequences that repeat in it.

use std::collections::HashSet;

use rusqlite::{OptionalExtension, params};
use serde::{Deserialize, Serialize};

use super::db::{Db, now_ms};
use super::{MemoryError, NamespaceId};
use crate::security::permission_gate::{Action, Permit};

const KEEP_FOR_MS: i64 = 30 * 24 * 60 * 60 * 1000;
/// A longer pause means the next step belongs to other work.
const PAUSE_MS: i64 = 10 * 60 * 1000;
const PATTERN_STEPS: std::ops::RangeInclusive<usize> = 3..=8;
const MIN_TIMES: usize = 3;
const MAX_PATTERNS: usize = 5;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ObservedApp {
    /// The bundle identifier on macOS, the program's file name on Windows.
    pub id: String,
    pub name: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum StepKind {
    Text,
    Button,
    Choice,
    List,
    Menu,
    Other,
}

const KINDS: [(StepKind, &str); 6] = [
    (StepKind::Text, "text"),
    (StepKind::Button, "button"),
    (StepKind::Choice, "choice"),
    (StepKind::List, "list"),
    (StepKind::Menu, "menu"),
    (StepKind::Other, "other"),
];

/// The app in use and the kind of control in it. This is all the observer ever learns.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Step {
    pub app: String,
    pub kind: StepKind,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Pattern {
    pub steps: Vec<Step>,
    pub times: usize,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Watch {
    pub namespace: NamespaceId,
    pub enabled: bool,
    pub apps: Vec<ObservedApp>,
}

/// What the user chose, or `None` if they never did.
pub async fn watch(db: &Db) -> Result<Option<Watch>, MemoryError> {
    Ok(db
        .call(|conn| {
            conn.query_row(
                "SELECT namespace_id, enabled, apps FROM observer",
                [],
                |row| {
                    Ok(Watch {
                        namespace: NamespaceId(row.get(0)?),
                        enabled: row.get(1)?,
                        apps: serde_json::from_str(&row.get::<_, String>(2)?).unwrap_or_default(),
                    })
                },
            )
            .optional()
        })
        .await?)
}

pub async fn set_watch(db: &Db, watch: Watch) -> Result<(), MemoryError> {
    // Fails if the namespace is gone.
    super::memory_agent(db, watch.namespace).await?;
    db.call(move |conn| {
        conn.execute(
            "INSERT INTO observer (id, namespace_id, enabled, apps) VALUES (1, ?1, ?2, ?3)
             ON CONFLICT (id) DO UPDATE SET namespace_id = ?1, enabled = ?2, apps = ?3",
            params![
                watch.namespace,
                watch.enabled,
                serde_json::json!(watch.apps).to_string()
            ],
        )
    })
    .await?;
    Ok(())
}

/// Stores a step, unless observing was turned off in the meantime.
pub async fn record(db: &Db, ns: NamespaceId, step: Step) -> Result<(), MemoryError> {
    let kind = KINDS
        .iter()
        .find(|(kind, _)| *kind == step.kind)
        .map_or("other", |(_, name)| name);
    db.call(move |conn| {
        let now = now_ms();
        conn.execute(
            "DELETE FROM observed_steps WHERE at < ?1",
            [now - KEEP_FOR_MS],
        )?;
        conn.execute(
            "INSERT INTO observed_steps (namespace_id, at, app, kind)
             SELECT ?1, ?2, ?3, ?4 FROM observer WHERE enabled AND namespace_id = ?1",
            params![ns, now, step.app, kind],
        )
    })
    .await?;
    Ok(())
}

pub async fn count(db: &Db, ns: NamespaceId) -> Result<i64, MemoryError> {
    Ok(db
        .call(move |conn| {
            conn.query_row(
                "SELECT count(*) FROM observed_steps WHERE namespace_id = ?1",
                [ns],
                |row| row.get(0),
            )
        })
        .await?)
}

/// Sequences seen several times, the most work first.
pub async fn patterns(db: &Db, ns: NamespaceId) -> Result<Vec<Pattern>, MemoryError> {
    let steps: Vec<(i64, Step)> = db
        .call(move |conn| {
            conn.prepare(
                "SELECT at, app, kind FROM observed_steps WHERE namespace_id = ?1 ORDER BY at, id",
            )?
            .query_map([ns], |row| {
                let name: String = row.get(2)?;
                let kind = KINDS.iter().find(|(_, known)| *known == name);
                Ok((
                    row.get(0)?,
                    Step {
                        app: row.get(1)?,
                        kind: kind.map_or(StepKind::Other, |(kind, _)| *kind),
                    },
                ))
            })?
            .collect()
        })
        .await?;
    tokio::task::spawn_blocking(move || find_patterns(&steps))
        .await
        .map_err(|_| super::db::DbError::TaskFailed.into())
}

pub async fn forget(db: &Db, permit: Permit) -> Result<(), MemoryError> {
    let (Action::ForgetObservations { namespace, .. }, _) = permit.into_parts() else {
        return Err(MemoryError::WrongPermit);
    };
    db.call(move |conn| {
        conn.execute(
            "DELETE FROM observed_steps WHERE namespace_id = ?1",
            [namespace],
        )
    })
    .await?;
    Ok(())
}

fn find_patterns(steps: &[(i64, Step)]) -> Vec<Pattern> {
    // One run of work each, without the same step twice in a row.
    let mut runs: Vec<Vec<&Step>> = Vec::new();
    let mut last = i64::MIN;
    for (at, step) in steps {
        if at.saturating_sub(last) > PAUSE_MS || runs.is_empty() {
            runs.push(Vec::new());
        }
        last = *at;
        if let Some(run) = runs.last_mut()
            && run.last() != Some(&step)
        {
            run.push(step);
        }
    }

    let mut found: Vec<Pattern> = Vec::new();
    let mut seen: HashSet<Vec<&Step>> = HashSet::new();
    for length in PATTERN_STEPS {
        for window in runs.iter().flat_map(|run| run.windows(length)) {
            if !seen.insert(window.to_vec()) || repeats_inside(window) {
                continue;
            }
            let times = runs.iter().map(|run| occurrences(run, window)).sum();
            if times >= MIN_TIMES {
                found.push(Pattern {
                    steps: window.iter().map(|&step| step.clone()).collect(),
                    times,
                });
            }
        }
    }
    found.sort_by_key(|pattern| std::cmp::Reverse(pattern.times * pattern.steps.len()));
    let mut kept: Vec<Pattern> = Vec::new();
    for pattern in found {
        // Looping work shows up once for each step it could start with.
        let known = |other: &Pattern| {
            let twice = [other.steps.as_slice(), &other.steps].concat();
            twice
                .windows(pattern.steps.len())
                .any(|window| window == pattern.steps)
        };
        if !kept.iter().any(known) {
            kept.push(pattern);
        }
        if kept.len() == MAX_PATTERNS {
            break;
        }
    }
    kept
}

/// `a b c a b c` is `a b c` twice, and `a b a` is only going back and forth.
fn repeats_inside(steps: &[&Step]) -> bool {
    (1..=(steps.len() / 2).max(2)).any(|n| steps[n..] == steps[..steps.len() - n])
}

/// How often `wanted` appears without overlapping itself.
fn occurrences(run: &[&Step], wanted: &[&Step]) -> usize {
    let (mut at, mut times) = (0, 0);
    while at + wanted.len() <= run.len() {
        if &run[at..at + wanted.len()] == wanted {
            times += 1;
            at += wanted.len();
        } else {
            at += 1;
        }
    }
    times
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `a` to `z` are apps. A dot is a long pause.
    fn steps(text: &str) -> Vec<(i64, Step)> {
        let mut at = 0;
        let mut steps = Vec::new();
        for app in text.chars() {
            at += if app == '.' { PAUSE_MS } else { 1_000 };
            if app != '.' {
                let app = app.to_string();
                steps.push((
                    at,
                    Step {
                        app,
                        kind: StepKind::Text,
                    },
                ));
            }
        }
        steps
    }

    fn found(text: &str) -> Vec<(String, usize)> {
        let name = |pattern: Pattern| {
            let apps = pattern.steps.into_iter().map(|step| step.app).collect();
            (apps, pattern.times)
        };
        find_patterns(&steps(text)).into_iter().map(name).collect()
    }

    #[test]
    fn finds_what_repeats_once_and_not_its_parts() {
        assert_eq!(found("abcabcabc"), [("abc".into(), 3)]);
        assert_eq!(found("abcd.xabcd.yabcd"), [("abcd".into(), 3)]);
        assert_eq!(found("aabbbc.abc.abcc"), [("abc".into(), 3)]);
        // Twice is chance, going back and forth is not a workflow, and a pause ends one.
        assert!(found("abc.abc").is_empty());
        assert!(found("abababababab").is_empty());
        assert!(found("ab.cab.cab.c").is_empty());
        assert!(found("").is_empty());
    }

    #[tokio::test]
    async fn stores_nothing_while_off_or_for_another_namespace() {
        let db = Db::in_memory().unwrap();
        let ns = NamespaceId(1);
        let step = || Step {
            app: "Notes".into(),
            kind: StepKind::Text,
        };
        record(&db, ns, step()).await.unwrap();
        assert_eq!(count(&db, ns).await.unwrap(), 0);
        for enabled in [true, false] {
            let watch = Watch {
                namespace: ns,
                enabled,
                apps: Vec::new(),
            };
            set_watch(&db, watch).await.unwrap();
            record(&db, ns, step()).await.unwrap();
            record(&db, NamespaceId(2), step()).await.unwrap();
        }
        assert_eq!(count(&db, ns).await.unwrap(), 1);
        assert_eq!(count(&db, NamespaceId(2)).await.unwrap(), 0);
    }
}
