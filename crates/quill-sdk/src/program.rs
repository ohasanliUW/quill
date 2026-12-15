//! Programs: the tenants of a Quill deployment.
//!
//! A program is one card program of a fintech, run through a processor and
//! sponsored by a bank. The fintech's customers, accounts and money are all
//! scoped to one program.

use std::{fmt, str::FromStr};

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

use crate::ParseError;

/// The longest program id.
pub const MAX_PROGRAM_ID_LEN: usize = 63;

/// A program's name for itself: lowercase letters, digits, `_` and `-`,
/// starting with a letter or digit. It appears in URLs and never changes.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
#[cfg_attr(feature = "sqlx", derive(sqlx::Type), sqlx(transparent))]
pub struct ProgramId(String);

impl ProgramId {
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl FromStr for ProgramId {
    type Err = ParseError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        let valid_char = |c: char| c.is_ascii_lowercase() || c.is_ascii_digit() || "_-".contains(c);
        let starts_well = s
            .chars()
            .next()
            .is_some_and(|c| c.is_ascii_lowercase() || c.is_ascii_digit());
        if s.len() > MAX_PROGRAM_ID_LEN || !starts_well || !s.chars().all(valid_char) {
            return Err(ParseError::new(
                "a program id of 1 to 63 characters: a-z 0-9 _ -, not starting with _ or -",
                s,
            ));
        }
        Ok(Self(s.to_owned()))
    }
}

impl TryFrom<String> for ProgramId {
    type Error = ParseError;

    fn try_from(s: String) -> Result<Self, Self::Error> {
        s.parse()
    }
}

impl From<ProgramId> for String {
    fn from(id: ProgramId) -> String {
        id.0
    }
}

impl fmt::Display for ProgramId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// How the program's cards are issued. Recorded for the operator; Quill does
/// not behave differently for any of them.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[cfg_attr(
    feature = "sqlx",
    derive(sqlx::Type),
    sqlx(type_name = "processor", rename_all = "snake_case")
)]
pub enum Processor {
    Stripe,
    Marqeta,
    /// A direct integration with a card network.
    Direct,
}

/// A program as the API shows it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProgramView {
    pub program_id: ProgramId,
    pub processor: Processor,
    pub created_at: DateTime<Utc>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn program_ids_are_url_safe_names() {
        for ok in ["acme", "acme-debit", "a_1", "0abc", &"x".repeat(63)] {
            assert!(ok.parse::<ProgramId>().is_ok(), "{ok}");
        }
        for bad in [
            "",
            "Acme",
            "-a",
            "_a",
            "a b",
            "a/b",
            "a.b",
            "é",
            &"x".repeat(64),
        ] {
            assert!(bad.parse::<ProgramId>().is_err(), "{bad:?}");
        }
    }

    #[test]
    fn program_id_is_validated_when_deserialized() {
        assert!(serde_json::from_str::<ProgramId>("\"acme\"").is_ok());
        assert!(serde_json::from_str::<ProgramId>("\"Acme\"").is_err());
    }
}
