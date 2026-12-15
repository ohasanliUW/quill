//! The rules an account's text fields must meet. One copy, used by the server
//! when it opens an account and by `quill-programs` when it reads a program
//! file, so a file the build accepts is a file the server accepts.

/// An input that breaks a rule, with a message for the person who sent it.
#[derive(Debug, thiserror::Error)]
#[error("{0}")]
pub struct ValidationError(pub String);

/// A short lowercase name: letters, digits and the given punctuation, not
/// starting with punctuation.
pub fn slug(
    field: &str,
    value: &str,
    max: usize,
    punctuation: &str,
) -> Result<(), ValidationError> {
    let ok_char = |c: char| c.is_ascii_lowercase() || c.is_ascii_digit() || punctuation.contains(c);
    let starts_well = value
        .chars()
        .next()
        .is_some_and(|c| c.is_ascii_lowercase() || c.is_ascii_digit());
    if !starts_well || value.chars().count() > max || !value.chars().all(ok_char) {
        return Err(ValidationError(format!(
            "{field} must be 1 to {max} characters: a-z, 0-9 and {}, not starting with punctuation",
            punctuation
                .chars()
                .map(String::from)
                .collect::<Vec<_>>()
                .join(" ")
        )));
    }
    Ok(())
}

/// Quill stores no customer identity, only the integrator's reference to it.
/// Holding these fields to the characters of an id keeps names and email
/// addresses out. It cannot tell a personal id from an opaque one; that is the
/// integrator's side of the bargain.
pub fn opaque_id(field: &str, value: &str, max: usize) -> Result<(), ValidationError> {
    let id_char = |c: char| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | ':' | '-');
    if value.is_empty() || value.chars().count() > max || !value.chars().all(id_char) {
        return Err(ValidationError(format!(
            "{field} must be an opaque id of 1 to {max} characters: letters, digits and . _ : -"
        )));
    }
    Ok(())
}

pub fn text(field: &str, value: &str, max: usize) -> Result<(), ValidationError> {
    if value.trim().is_empty() {
        return Err(ValidationError(format!("{field} must not be empty")));
    }
    if value.chars().count() > max {
        return Err(ValidationError(format!(
            "{field} must be at most {max} characters"
        )));
    }
    Ok(())
}
