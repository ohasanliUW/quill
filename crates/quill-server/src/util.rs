//! Small helpers shared across modules.

/// A lookup that should match at most once matched more than once.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("expected at most one item, found more")]
pub struct MoreThanOne;

/// For results of a lookup by a unique key: zero or one item is fine, more
/// than one means something is wrong, and is an error rather than a silent
/// pick of the first.
///
/// ```text
/// let state = ledger.lookup_accounts(&[id]).await?.one_or_none()?;
/// ```
pub trait OneOrNone: IntoIterator + Sized {
    fn one_or_none(self) -> Result<Option<Self::Item>, MoreThanOne> {
        let mut items = self.into_iter();
        let first = items.next();
        match items.next() {
            None => Ok(first),
            Some(_) => Err(MoreThanOne),
        }
    }
}

impl<I: IntoIterator> OneOrNone for I {}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn none_one_and_many() {
        assert_eq!(Vec::<u8>::new().one_or_none(), Ok(None));
        assert_eq!(vec![7].one_or_none(), Ok(Some(7)));
        assert_eq!(vec![7, 8].one_or_none(), Err(MoreThanOne));
        assert_eq!([1, 2, 3].one_or_none(), Err(MoreThanOne));
    }

    #[test]
    fn works_on_any_iterator_and_stops_after_the_second_item() {
        let mut pulled = 0;
        let many = std::iter::from_fn(|| {
            pulled += 1;
            Some(pulled)
        });
        assert_eq!(many.one_or_none(), Err(MoreThanOne));
        assert_eq!(pulled, 2);
        assert_eq!(Some(5).one_or_none(), Ok(Some(5)));
    }
}
