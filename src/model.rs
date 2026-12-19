//! Core value types shared by the store, the hooks and the MCP server.

use std::fmt;
use std::str::FromStr;

use rusqlite::ToSql;
use rusqlite::types::{FromSql, FromSqlError, FromSqlResult, ToSqlOutput, ValueRef};

/// Implements `as_str`, `Display`, `FromStr` and SQLite conversion for an enum
/// that is stored as one of a fixed set of lowercase strings.
macro_rules! text_enum {
    ($name:ident { $($variant:ident => $text:literal),+ $(,)? }) => {
        impl $name {
            pub const ALL: &'static [$name] = &[$($name::$variant),+];

            pub fn as_str(self) -> &'static str {
                match self { $($name::$variant => $text),+ }
            }
        }

        impl fmt::Display for $name {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str(self.as_str())
            }
        }

        impl FromStr for $name {
            type Err = String;
            fn from_str(s: &str) -> Result<Self, String> {
                match s.trim().to_ascii_lowercase().as_str() {
                    $($text => Ok($name::$variant),)+
                    other => Err(format!(
                        "unknown {} '{}' (expected one of: {})",
                        stringify!($name).to_ascii_lowercase(),
                        other,
                        [$($text),+].join(", ")
                    )),
                }
            }
        }

        impl FromSql for $name {
            fn column_result(value: ValueRef<'_>) -> FromSqlResult<Self> {
                let text = value.as_str()?;
                text.parse().map_err(|e: String| FromSqlError::Other(e.into()))
            }
        }

        impl ToSql for $name {
            fn to_sql(&self) -> rusqlite::Result<ToSqlOutput<'_>> {
                Ok(ToSqlOutput::from(self.as_str()))
            }
        }
    };
}

/// What sort of memory this is. Rules outrank decisions, decisions outrank
/// facts, facts outrank events.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Kind {
    Rule,
    Decision,
    Fact,
    Event,
}
text_enum!(Kind { Rule => "rule", Decision => "decision", Fact => "fact", Event => "event" });

impl Kind {
    /// Multiplier applied to a memory's score. A lesson ("don't do X, because")
    /// is worth more context than a record of what happened.
    pub fn weight(self) -> f64 {
        match self {
            Kind::Rule => 1.0,
            Kind::Decision => 0.85,
            Kind::Fact => 0.7,
            Kind::Event => 0.5,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Status {
    Active,
    Suspect,
    Retired,
}
text_enum!(Status { Active => "active", Suspect => "suspect", Retired => "retired" });

impl Status {
    /// Validity multiplier: a suspect memory counts half, a retired one never.
    pub fn weight(self) -> f64 {
        match self {
            Status::Active => 1.0,
            Status::Suspect => 0.5,
            Status::Retired => 0.0,
        }
    }
}

/// How a memory came to be written. v1 only ever writes `Manual` and
/// `ApprovedSuggestion`; `Auto` is reserved (see [`crate::gate`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Origin {
    Manual,
    ApprovedSuggestion,
    Auto,
}
text_enum!(Origin { Manual => "manual", ApprovedSuggestion => "approved_suggestion", Auto => "auto" });

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AnchorKind {
    FileSpan,
    Commit,
    Url,
    Symbol,
}
text_enum!(AnchorKind { FileSpan => "file_span", Commit => "commit", Url => "url", Symbol => "symbol" });

/// The result of the last check of one anchor.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AnchorState {
    /// The source still matches the fingerprint.
    Ok,
    /// The source exists but its content differs.
    Changed,
    /// The file, commit or symbol cannot be found.
    Missing,
    /// Muistio cannot check this kind of anchor (URLs in v1).
    Unverifiable,
    /// The check itself failed (e.g. git not installed); status is left alone.
    Error,
}
text_enum!(AnchorState {
    Ok => "ok", Changed => "changed", Missing => "missing",
    Unverifiable => "unverifiable", Error => "error"
});

impl AnchorState {
    /// Whether this state makes the memory suspect.
    pub fn is_broken(self) -> bool {
        matches!(self, AnchorState::Changed | AnchorState::Missing)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SuggestionStatus {
    Pending,
    Approved,
    Rejected,
}
text_enum!(SuggestionStatus { Pending => "pending", Approved => "approved", Rejected => "rejected" });

#[derive(Clone, Debug, PartialEq)]
pub struct Anchor {
    pub id: i64,
    pub memory_id: i64,
    pub kind: AnchorKind,
    /// Human readable target as the user gave it (normalized).
    pub target: String,
    /// Normalized file path (file_span, symbol) or repository root (commit).
    pub path: Option<String>,
    pub line_start: Option<u32>,
    pub line_end: Option<u32>,
    pub fingerprint: String,
    pub file_size: Option<i64>,
    pub file_mtime: Option<i64>,
    pub state: AnchorState,
    pub reason: Option<String>,
    pub checked_at: Option<String>,
    /// Last time the source was seen matching the fingerprint.
    pub verified_at: String,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Memory {
    pub id: i64,
    pub kind: Kind,
    pub origin: Origin,
    pub title: String,
    pub body: String,
    /// `None` means global: relevant in every project.
    pub project: Option<String>,
    pub status: Status,
    pub status_reason: Option<String>,
    pub confidence: f64,
    pub created_at: String,
    pub updated_at: Option<String>,
    /// Stable key for idempotent imports, e.g. `claude-memory:foo.md`.
    pub source_key: Option<String>,
    /// Extra words this memory should be found by (searched like the title),
    /// e.g. the same term in another language.
    pub aliases: Vec<String>,
    pub anchors: Vec<Anchor>,
}

/// An anchor ready to be stored: already resolved and fingerprinted.
#[derive(Clone, Debug, PartialEq)]
pub struct NewAnchor {
    pub kind: AnchorKind,
    pub target: String,
    pub path: Option<String>,
    pub line_start: Option<u32>,
    pub line_end: Option<u32>,
    pub fingerprint: String,
    pub file_size: Option<i64>,
    pub file_mtime: Option<i64>,
    pub state: AnchorState,
    pub reason: Option<String>,
}

/// A memory as the caller wants it written. Goes through [`crate::gate`].
#[derive(Clone, Debug, PartialEq)]
pub struct NewMemory {
    pub kind: Kind,
    pub title: String,
    pub body: String,
    pub project: Option<String>,
    pub anchors: Vec<NewAnchor>,
    pub source_key: Option<String>,
    /// See [`Memory::aliases`]. When an existing memory is updated (same
    /// `source_key`), an empty list keeps the aliases it has.
    pub aliases: Vec<String>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Suggestion {
    pub id: i64,
    pub kind: Kind,
    pub title: String,
    pub body: String,
    pub project: Option<String>,
    pub session_id: Option<String>,
    pub status: SuggestionStatus,
    pub memory_id: Option<i64>,
    pub created_at: String,
    /// The other tool's record it was offered from (`claude-mem:<hash>`).
    pub source_key: Option<String>,
}

/// Which memories a query may see.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Scope {
    /// Memories of this project plus global ones.
    Project(String),
    /// Global memories only.
    Global,
    /// Everything.
    All,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn text_enums_round_trip_and_reject_unknown() {
        for k in Kind::ALL {
            assert_eq!(k.as_str().parse::<Kind>().unwrap(), *k);
        }
        assert_eq!(" RULE ".parse::<Kind>().unwrap(), Kind::Rule);
        let err = "lesson".parse::<Kind>().unwrap_err();
        assert!(err.contains("rule, decision, fact, event"), "{err}");
    }

    #[test]
    fn kind_weights_order_rules_first() {
        assert!(Kind::Rule.weight() > Kind::Decision.weight());
        assert!(Kind::Decision.weight() > Kind::Fact.weight());
        assert!(Kind::Fact.weight() > Kind::Event.weight());
    }

    #[test]
    fn suspect_is_half_weight() {
        assert_eq!(Status::Suspect.weight() * 2.0, Status::Active.weight());
    }
}
