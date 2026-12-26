//! Guesses what a folder is used for from folder names and file extensions, and suggests
//! tools for it. It never opens a file, and nothing it sees leaves the computer.

use std::collections::{HashMap, VecDeque};
use std::path::Path;

use serde::Serialize;

use crate::security::permission_gate::{Action, Permit};

const MAX_DEPTH: usize = 4;
const MAX_ENTRIES: usize = 20_000;
/// Fewer files than this say nothing about how someone works.
const MIN_FILES: usize = 3;
/// Made by tools rather than by the user, and large enough to hide everything else.
const GENERATED: &[&str] = &[
    "node_modules",
    "target",
    "dist",
    "build",
    "vendor",
    "venv",
    "__pycache__",
];

#[derive(Debug, thiserror::Error)]
pub enum ProfilerError {
    #[error("this permission is for a different action")]
    WrongPermit,
    #[error("could not read the folder: {0}")]
    Io(#[from] std::io::Error),
}

#[derive(Debug, Default, PartialEq)]
pub struct FolderProfile {
    extensions: HashMap<String, usize>,
    folders: Vec<String>,
    /// False if the scan stopped at the entry limit.
    complete: bool,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct FolderReport {
    pub complete: bool,
    pub fields: Vec<Field>,
}

/// One kind of work the folder seems to be for.
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Field {
    pub name: &'static str,
    /// What suggested it, such as "42 .rs".
    pub evidence: Vec<String>,
    pub suggestions: &'static [Suggestion],
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Suggestion {
    pub name: &'static str,
    /// Set when this is an agent the app can run.
    pub agent_id: Option<&'static str>,
    pub reason: &'static str,
}

struct Rule {
    name: &'static str,
    extensions: &'static [&'static str],
    /// Counted like files, since a folder called "invoices" says as much as a few of them.
    folders: &'static [&'static str],
    suggestions: &'static [Suggestion],
}

const fn agent(id: &'static str, name: &'static str, reason: &'static str) -> Suggestion {
    Suggestion {
        name,
        agent_id: Some(id),
        reason,
    }
}

const fn tool(name: &'static str, reason: &'static str) -> Suggestion {
    Suggestion {
        name,
        agent_id: None,
        reason,
    }
}

const PRIVATE: Suggestion = agent(
    "ollama",
    "Ollama",
    "Runs on this computer, so private files stay here.",
);

static RULES: &[Rule] = &[
    Rule {
        name: "Software development",
        extensions: &[
            "rs", "ts", "js", "py", "go", "java", "kt", "cs", "cpp", "c", "h", "swift", "rb",
            "php", "sql", "sh",
        ],
        folders: &["src", "tests", "migrations"],
        suggestions: &[
            agent("claude", "Claude Code", "Reads and edits whole projects."),
            agent(
                "codex",
                "Codex",
                "A second opinion on code, in its own sandbox.",
            ),
            tool(
                "GitHub MCP server",
                "Gives agents your issues and pull requests.",
            ),
        ],
    },
    Rule {
        name: "Web interfaces",
        extensions: &["html", "css", "scss", "tsx", "jsx", "vue", "svelte"],
        folders: &["components", "pages"],
        suggestions: &[
            agent("claude", "Claude Code", "Reads and edits whole projects."),
            tool(
                "Playwright MCP server",
                "Lets agents open and test your pages.",
            ),
        ],
    },
    Rule {
        name: "Data analysis",
        extensions: &["ipynb", "csv", "tsv", "parquet", "r", "rmd", "sav"],
        folders: &["notebooks", "datasets"],
        suggestions: &[
            agent(
                "claude",
                "Claude Code",
                "Writes and explains analysis scripts.",
            ),
            PRIVATE,
        ],
    },
    Rule {
        name: "Documents and spreadsheets",
        extensions: &["docx", "doc", "xlsx", "xls", "pptx", "ppt", "pdf", "odt"],
        folders: &[
            "contracts",
            "invoices",
            "reports",
            "hợp đồng",
            "hóa đơn",
            "báo cáo",
        ],
        suggestions: &[
            PRIVATE,
            agent(
                "antigravity",
                "Antigravity",
                "Summarizes and drafts, with web search.",
            ),
        ],
    },
    Rule {
        name: "Writing and notes",
        extensions: &["md", "txt", "tex", "rtf"],
        folders: &["notes", "drafts", "ghi chú"],
        suggestions: &[
            agent(
                "antigravity",
                "Antigravity",
                "Summarizes and drafts, with web search.",
            ),
            PRIVATE,
        ],
    },
    Rule {
        name: "Design",
        extensions: &["fig", "sketch", "psd", "ai", "xd", "indd", "svg"],
        folders: &["mockups", "brand", "logos"],
        suggestions: &[tool("Figma MCP server", "Lets agents read your designs.")],
    },
    Rule {
        name: "3D and games",
        extensions: &["blend", "fbx", "obj", "glb", "unity", "prefab", "uasset"],
        folders: &["models", "textures"],
        suggestions: &[tool(
            "Blender MCP server",
            "Lets agents build and change scenes.",
        )],
    },
];

/// Reads names only, inside the folder the permit covers.
pub fn scan(permit: Permit) -> Result<FolderProfile, ProfilerError> {
    let (Action::Read { path }, _) = permit.into_parts() else {
        return Err(ProfilerError::WrongPermit);
    };
    let mut profile = FolderProfile {
        complete: true,
        ..Default::default()
    };
    let mut entries = 0;
    // Nearest folders first, so the limit cuts off the deepest ones.
    let mut queue = VecDeque::from([(path, 1)]);
    while let Some((folder, depth)) = queue.pop_front() {
        let listing = match std::fs::read_dir(&folder) {
            Ok(listing) => listing,
            Err(error) if depth == 1 => return Err(error.into()),
            Err(_) => continue, // one private subfolder should not end the scan
        };
        for entry in listing.flatten() {
            entries += 1;
            if entries > MAX_ENTRIES {
                profile.complete = false;
                return Ok(profile);
            }
            let name = entry.file_name().to_string_lossy().to_lowercase();
            let Ok(kind) = entry.file_type() else {
                continue;
            };
            if name.starts_with('.') {
                continue;
            }
            if kind.is_dir() && !GENERATED.contains(&name.as_str()) {
                if depth < MAX_DEPTH {
                    queue.push_back((entry.path(), depth + 1));
                }
                profile.folders.push(name);
            } else if kind.is_file()
                && let Some(extension) = Path::new(&name).extension().and_then(|e| e.to_str())
            {
                *profile.extensions.entry(extension.to_owned()).or_default() += 1;
            }
        }
    }
    Ok(profile)
}

/// Up to three kinds of work, the most common first.
pub fn recommend(profile: &FolderProfile) -> FolderReport {
    let mut fields: Vec<(usize, Field)> = RULES
        .iter()
        .filter_map(|rule| {
            let mut found: Vec<(usize, &str)> = rule
                .extensions
                .iter()
                .filter_map(|e| Some((*profile.extensions.get(*e)?, *e)))
                .collect();
            found.sort_by(|a, b| b.cmp(a));
            let named = profile
                .folders
                .iter()
                .filter(|name| rule.folders.contains(&name.as_str()))
                .count();
            let files: usize = found.iter().map(|(count, _)| count).sum();
            if files < MIN_FILES {
                return None;
            }
            let evidence = found
                .iter()
                .take(3)
                .map(|(count, extension)| format!("{count} .{extension}"))
                .collect();
            let field = Field {
                name: rule.name,
                evidence,
                suggestions: rule.suggestions,
            };
            Some((files + named, field))
        })
        .collect();
    fields.sort_by_key(|(score, _)| std::cmp::Reverse(*score));
    FolderReport {
        complete: profile.complete,
        fields: fields.into_iter().take(3).map(|(_, field)| field).collect(),
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;
    use crate::memory::db::Db;
    use crate::security::permission_gate::{Access, PermissionGate};

    async fn profile_of(paths: &[&str]) -> FolderProfile {
        let root = tempfile::tempdir().unwrap();
        let work = root.path().join("work");
        std::fs::create_dir_all(root.path().join("data")).unwrap();
        for path in paths {
            let path = work.join(path);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, "").unwrap();
        }
        let (tx, _) = tokio::sync::mpsc::unbounded_channel();
        let db = Db::in_memory().unwrap();
        let gate = PermissionGate::new(db, &root.path().join("data"), Duration::ZERO, tx)
            .await
            .unwrap();
        gate.add_dir(&work, Access::Read).await.unwrap();
        let permit = gate
            .authorize("user", Action::Read { path: work })
            .await
            .unwrap();
        scan(permit).unwrap()
    }

    #[tokio::test]
    async fn counts_names_and_leaves_out_hidden_generated_and_deep_files() {
        let profile = profile_of(&[
            "src/main.rs",
            "a/b/c/four.rs",
            "a/b/c/d/five.rs",
            ".git/x.rs",
            ".env",
            "node_modules/x/y.js",
        ])
        .await;
        assert_eq!(profile.extensions, HashMap::from([("rs".into(), 2)]));
        assert!(profile.complete);
    }

    #[tokio::test]
    async fn suggests_tools_for_the_most_common_work_first() {
        let profile = profile_of(&[
            "Hợp đồng/a.docx",
            "Hợp đồng/b.docx",
            "Hợp đồng/c.PDF",
            "x/a.xlsx",
            "x/a.md",
            "x/b.md",
            "x/c.md",
            "one.rs",
        ])
        .await;
        let report = recommend(&profile);
        let names: Vec<_> = report.fields.iter().map(|field| field.name).collect();
        assert_eq!(names, ["Documents and spreadsheets", "Writing and notes"]);
        assert_eq!(report.fields[0].evidence, ["2 .docx", "1 .xlsx", "1 .pdf"]);
        assert_eq!(report.fields[0].suggestions[0].agent_id, Some("ollama"));
    }

    #[test]
    fn suggested_agents_exist() {
        for suggestion in RULES.iter().flat_map(|rule| rule.suggestions) {
            assert!(
                suggestion
                    .agent_id
                    .is_none_or(|id| crate::agents::spec(id).is_some())
            );
        }
    }
}
