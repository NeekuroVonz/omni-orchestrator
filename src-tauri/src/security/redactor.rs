//! Masks secrets before text leaves the machine or is stored.
//!
//! When a rule is unsure it masks: a masked word is a nuisance, a leaked key is not.

use std::borrow::Cow;
use std::collections::HashMap;
use std::sync::LazyLock;

use regex::{Captures, Regex};
use serde::Serialize;

/// Text that has been through [`redact`]. Nothing else can build one, so a function
/// that takes `&Redacted` cannot be handed raw text by mistake.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(transparent)]
pub struct Redacted(String);

impl Redacted {
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum SecretKind {
    PrivateKey,
    Token,
    UrlPassword,
    NamedSecret,
    EnvValue,
    HighEntropy,
}

impl SecretKind {
    const fn mask(self) -> &'static str {
        match self {
            Self::PrivateKey => "[REDACTED:private_key]",
            Self::Token => "[REDACTED:token]",
            Self::UrlPassword => "[REDACTED:url_password]",
            Self::NamedSecret => "[REDACTED:named_secret]",
            Self::EnvValue => "[REDACTED:env_value]",
            Self::HighEntropy => "[REDACTED:high_entropy]",
        }
    }
}

/// How many secrets of one kind were masked. Never holds the secret itself.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Finding {
    pub kind: SecretKind,
    pub count: usize,
}

#[derive(Debug, Clone)]
pub struct Redaction {
    pub text: Redacted,
    pub findings: Vec<Finding>,
}

const KEY_BEGIN: &str = r"-----BEGIN [A-Z0-9 ]*PRIVATE KEY(?: BLOCK)?-----";
const KEY_END: &str = r"-----END [A-Z0-9 ]*PRIVATE KEY(?: BLOCK)?-----";

struct Rules {
    key_begin: Regex,
    key_end: Regex,
    /// Each keeps groups `pre` and `post` and masks `secret`.
    ordered: Vec<(SecretKind, Regex)>,
    candidate: Regex,
    uuid: Regex,
}

// The patterns are constants and every test runs them, so a bad one cannot ship.
#[allow(clippy::expect_used)]
static RULES: LazyLock<Rules> = LazyLock::new(|| {
    let re = |pattern: &str| Regex::new(pattern).expect("redactor pattern is valid");

    let tokens = [
        r"sk-[A-Za-z0-9_-]{20,}",                              // Anthropic, OpenAI
        r"AIza[0-9A-Za-z_-]{30,}",                             // Google API key
        r"ya29\.[0-9A-Za-z._-]{20,}",                          // Google access token
        r"GOCSPX-[0-9A-Za-z_-]{20,}",                          // Google client secret
        r"\b(?:AKIA|ASIA)[0-9A-Z]{16}\b",                      // AWS key ID
        r"\bgh[pousr]_[A-Za-z0-9]{30,}",                       // GitHub
        r"\bgithub_pat_[A-Za-z0-9_]{22,}",                     // GitHub fine-grained
        r"\bglpat-[A-Za-z0-9_-]{16,}",                         // GitLab
        r"\bxox[a-z]-[A-Za-z0-9-]{10,}",                       // Slack
        r"https://hooks\.slack\.com/services/[A-Za-z0-9/_-]+", // Slack webhook
        r"\b[rs]k_(?:live|test)_[A-Za-z0-9]{16,}",             // Stripe
        r"\bhf_[A-Za-z0-9]{20,}",                              // Hugging Face
        r"\bnpm_[A-Za-z0-9]{30,}",                             // npm
        r"\beyJ[A-Za-z0-9_-]{8,}\.[A-Za-z0-9_-]{8,}(?:\.[A-Za-z0-9_-]*)?", // JWT
    ]
    .join("|");

    // `token` but not `tokens`, so `max_tokens: 4096` survives.
    let name = r"(?:passw(?:or)?d|passphrase|pwd|secret|token|api[_-]?key|access[_-]?key|private[_-]?key|encryption[_-]?key|auth[_-]?key|credentials?|connection[_-]?string)";

    Rules {
        key_begin: re(KEY_BEGIN),
        key_end: re(KEY_END),
        ordered: vec![
            (
                SecretKind::PrivateKey,
                re(&format!(r"(?s)(?<secret>{KEY_BEGIN}.*?(?:{KEY_END}|\z))")),
            ),
            (SecretKind::Token, re(&format!("(?<secret>{tokens})"))),
            (
                SecretKind::UrlPassword,
                re(
                    r#"(?<pre>[A-Za-z][A-Za-z0-9+.-]*://[^\s:/@"']*:)(?<secret>[^\s/"']+)(?<post>@)"#,
                ),
            ),
            (
                SecretKind::Token,
                re(r"(?i)(?<pre>\b(?:bearer|basic)\s+)(?<secret>[A-Za-z0-9._~+/=-]{16,})"),
            ),
            (
                SecretKind::EnvValue,
                re(r"(?m)(?<pre>^[ \t]*(?:export[ \t]+)?[A-Z][A-Z0-9_]+=)(?<secret>[^\r\n]+)"),
            ),
            (
                SecretKind::NamedSecret,
                re(&format!(
                    r#"(?i)(?<pre>{name}(?:[_-][A-Z0-9_-]*)?\\?["']?\s*(?:=|:)\s*\\?["'])(?<secret>[^"'\r\n\\]+)"#
                )),
            ),
            (
                SecretKind::NamedSecret,
                re(&format!(
                    r#"(?i)(?<pre>{name}(?:[_-][A-Z0-9_-]*)?["']?\s*(?:=|:)\s*)(?<secret>[^\s"',;}})\\]+)"#
                )),
            ),
            (
                SecretKind::NamedSecret,
                re(&format!(
                    r#"(?i)(?<pre>--?[A-Z0-9-]*{name}\s+)(?<secret>[^\s"'-][^\s"']*)"#
                )),
            ),
        ],
        candidate: re(r"[A-Za-z0-9+/_=-]{24,}"),
        uuid: re(r"(?i)^[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$"),
    }
});

pub fn redact(input: &str) -> Redaction {
    let mut findings: Vec<Finding> = Vec::new();
    let mut found = |kind: SecretKind| match findings.iter_mut().find(|f| f.kind == kind) {
        Some(finding) => finding.count += 1,
        None => findings.push(Finding { kind, count: 1 }),
    };

    let mut text = Cow::Borrowed(input);
    for (kind, regex) in &RULES.ordered {
        let replaced = regex.replace_all(&text, |caps: &Captures| {
            let secret = caps.name("secret").map_or("", |m| m.as_str());
            if is_placeholder(secret) {
                return caps[0].to_owned();
            }
            found(*kind);
            let group = |name| caps.name(name).map_or("", |m| m.as_str());
            format!("{}{}{}", group("pre"), kind.mask(), group("post"))
        });
        if let Cow::Owned(owned) = replaced {
            text = Cow::Owned(owned);
        }
    }

    let masked = RULES.candidate.replace_all(&text, |caps: &Captures| {
        if looks_random(&caps[0]) {
            found(SecretKind::HighEntropy);
            SecretKind::HighEntropy.mask().to_owned()
        } else {
            caps[0].to_owned()
        }
    });

    Redaction {
        text: Redacted(masked.into_owned()),
        findings,
    }
}

/// Values that follow a sensitive name but are not secrets: masks already applied,
/// type names in source code, and references to a variable.
fn is_placeholder(value: &str) -> bool {
    const HARMLESS: &[&str] = &[
        "true",
        "false",
        "null",
        "none",
        "undefined",
        "string",
        "str",
        "&str",
        "number",
        "boolean",
        "bool",
    ];
    value.starts_with("[REDACTED")
        || HARMLESS.contains(&value.to_ascii_lowercase().as_str())
        || value
            .strip_prefix('$')
            .map(|rest| rest.trim_start_matches('{').trim_end_matches('}'))
            .is_some_and(|name| {
                name.len() > 1
                    && name
                        .chars()
                        .all(|c| c.is_ascii_uppercase() || c.is_ascii_digit() || c == '_')
            })
}

fn looks_random(token: &str) -> bool {
    let has = |test: fn(&char) -> bool| token.chars().any(|c| test(&c));
    let (lower, upper, digit) = (
        has(char::is_ascii_lowercase),
        has(char::is_ascii_uppercase),
        has(char::is_ascii_digit),
    );
    if !digit || !(lower || upper) || RULES.uuid.is_match(token) {
        return false;
    }
    // Git and SHA hashes are common in agent output and are not secret by themselves.
    if token.chars().all(|c| c.is_ascii_hexdigit()) && matches!(token.len(), 32 | 40 | 64 | 128) {
        return false;
    }
    // Paths and slugs repeat letters, so they stay under the higher bar for mixed text.
    let threshold = if token.contains(['/', '-', '_']) {
        4.5
    } else {
        3.9
    };
    entropy(token) >= threshold
}

/// Shannon entropy in bits per character.
fn entropy(token: &str) -> f64 {
    let mut counts: HashMap<char, f64> = HashMap::new();
    for c in token.chars() {
        *counts.entry(c).or_default() += 1.0;
    }
    let len = token.chars().count() as f64;
    counts.values().map(|n| -(n / len) * (n / len).log2()).sum()
}

/// Redacts streamed text one whole line at a time, so a secret split across two
/// chunks, or a private key split across lines, is still caught.
#[derive(Default)]
pub struct LineRedactor {
    buffer: String,
    in_private_key: bool,
}

/// A line longer than this is redacted and released early.
const MAX_LINE: usize = 256 * 1024;

impl LineRedactor {
    pub fn push(&mut self, chunk: &str) -> Vec<Redacted> {
        self.buffer.push_str(chunk);
        let mut lines = Vec::new();
        while let Some(end) = self.buffer.find('\n') {
            let line: String = self.buffer.drain(..=end).collect();
            lines.extend(self.line(line.trim_end_matches(['\r', '\n'])));
        }
        if self.buffer.len() > MAX_LINE {
            lines.extend(self.finish());
        }
        lines
    }

    pub fn finish(&mut self) -> Option<Redacted> {
        let rest = std::mem::take(&mut self.buffer);
        if rest.is_empty() {
            None
        } else {
            self.line(&rest)
        }
    }

    fn line(&mut self, line: &str) -> Option<Redacted> {
        if self.in_private_key {
            self.in_private_key = !RULES.key_end.is_match(line);
            return None;
        }
        self.in_private_key = RULES
            .key_begin
            .find_iter(line)
            .last()
            .is_some_and(|begin| !RULES.key_end.is_match(&line[begin.end()..]));
        Some(redact(line).text)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // Built at run time so secret scanners do not flag this file.
    fn fake(prefix: &str, body: &str) -> String {
        format!("{prefix}{body}")
    }
    const BODY: &str = "a8Kq2LmZ9xWv4TnB7cRf1YpD6sHg3JuE5oNi";

    #[track_caller]
    fn assert_masked(input: &str, secret: &str) {
        let out = redact(input);
        assert!(
            !out.text.as_str().contains(secret),
            "leaked: {}",
            out.text.as_str()
        );
        assert!(!out.findings.is_empty());
    }

    #[track_caller]
    fn assert_untouched(input: &str) {
        assert_eq!(redact(input).text.as_str(), input);
    }

    #[test]
    fn masks_known_token_formats() {
        for prefix in [
            "sk-ant-api03-",
            "sk-proj-",
            "sk-",
            "AIza",
            "ya29.",
            "GOCSPX-",
            "ghp_",
            "github_pat_",
            "glpat-",
            "xoxb-",
            "sk_live_",
            "hf_",
            "npm_",
        ] {
            let token = fake(prefix, BODY);
            assert_masked(&format!("use {token} please"), &token);
            assert_masked(&format!("{{\"text\":\"{token}\"}}"), &token);
        }
        let aws = fake("AKIA", "IOSFODNN7EXAMPLE");
        assert_masked(&aws, &aws);
        let jwt = fake(
            "eyJ",
            "hbGciOiJIUzI1NiJ9.eyJzdWIiOiIxMjM0In0.dozjgNryP4J3jVmN",
        );
        assert_masked(&format!("cookie {jwt}"), &jwt);
    }

    #[test]
    fn masks_private_keys_even_when_cut_off() {
        let key = "-----BEGIN RSA PRIVATE KEY-----\nMIIabc\nshort\n-----END RSA PRIVATE KEY-----";
        assert_eq!(
            redact(&format!("a\n{key}\nb")).text.as_str(),
            "a\n[REDACTED:private_key]\nb"
        );
        assert_masked("-----BEGIN OPENSSH PRIVATE KEY-----\nb3Bl", "b3Bl");
    }

    #[test]
    fn masks_passwords_in_urls() {
        let out = redact("postgres://admin:hunter2@db.local:5432/app");
        assert_eq!(
            out.text.as_str(),
            "postgres://admin:[REDACTED:url_password]@db.local:5432/app"
        );
        assert_masked("redis://:p@ss@cache", "p@ss");
    }

    #[test]
    fn masks_named_secrets_in_any_syntax() {
        for input in [
            "password=hunter2",
            "password: hunter2",
            "db_password = 'hunter2'",
            r#"{"clientSecret": "hunter2"}"#,
            r#"{\"api_key\": \"hunter2\"}"#,
            "apiKey:hunter2",
            "secret_key_base: hunter2",
            "mysql --password hunter2 -u root",
            "Authorization: Bearer hunter2hunter2hunter2",
        ] {
            assert_masked(input, "hunter2");
        }
        assert_masked(r#"password = "two words""#, "words");
    }

    #[test]
    fn masks_every_value_in_a_dotenv_paste() {
        let out = redact("# local\nDB_HOST=10.0.0.4\nexport REGION=ap-1 # x\n\nname=ok");
        assert_eq!(
            out.text.as_str(),
            "# local\nDB_HOST=[REDACTED:env_value]\nexport REGION=[REDACTED:env_value]\n\nname=ok"
        );
        assert_eq!(
            out.findings,
            [Finding {
                kind: SecretKind::EnvValue,
                count: 2
            }]
        );
    }

    #[test]
    fn masks_unlabelled_random_strings() {
        assert_masked(&format!("it is {BODY}"), BODY);
        let aws_secret = fake("wJalrXUtnFEMI/K7MDENG/", "bPxRfiCYEXAMPLEKEY9z");
        assert_masked(&aws_secret, &aws_secret);
    }

    #[test]
    fn leaves_ordinary_text_alone() {
        for input in [
            "Refactor the login page and add tests.",
            "Giải thích đoạn mã này giúp tôi",
            "commit 9fceb02d0ae598e95dc970b74767f19372d61af8",
            "id 123e4567-e89b-12d3-a456-426614174000",
            "/Users/minh/Projects/web-app-2/src/components/HeaderNavigation.tsx",
            "https://github.com/tauri-apps/tauri/blob/dev/crates/tauri/src/app.rs#L120",
            "max_tokens: 4096",
            "fn login(token: &str, password: String)",
            "curl -H \"X-Api-Key: $API_KEY\"",
            "this-is-a-long-kebab-case-branch-name-2026",
            "claude-opus-4-5-20251101-with-extended-thinking",
        ] {
            assert_untouched(input);
        }
    }

    #[test]
    fn redacting_twice_changes_nothing() {
        let once = redact(&format!(
            "API_KEY={BODY}\npassword: x1\npostgres://a:b@c {BODY}"
        ));
        assert_eq!(redact(once.text.as_str()).text, once.text);
    }

    #[test]
    fn stream_catches_a_secret_split_across_chunks() {
        let mut stream = LineRedactor::default();
        let token = fake("ghp_", BODY);
        let (a, b) = token.split_at(12);
        assert!(stream.push(&format!("key {a}")).is_empty());
        let lines = stream.push(&format!("{b} end\nnext"));
        assert_eq!(lines[0].as_str(), "key [REDACTED:token] end");
        assert_eq!(stream.finish().unwrap().as_str(), "next");
        assert!(stream.finish().is_none());
    }

    #[test]
    fn stream_drops_every_line_of_a_private_key() {
        let mut stream = LineRedactor::default();
        let lines = stream.push(
            "before\n-----BEGIN EC PRIVATE KEY-----\nMHcC\nAQ==\n-----END EC PRIVATE KEY-----\nafter\n",
        );
        let text: Vec<_> = lines.iter().map(Redacted::as_str).collect();
        assert_eq!(text, ["before", "[REDACTED:private_key]", "after"]);
    }
}
