use std::{fmt, str::FromStr};

use serde::{Deserialize, Serialize};

use crate::ParseError;

/// A currency the ledger holds. A TigerBeetle ledger holds one currency, so
/// TigerBeetle itself refuses a transfer between accounts in different ones.
/// Which ledger a program's accounts of a currency live on is the server's
/// business: each program has its own ledger for each currency.
///
/// Adding a currency is a code change: add a variant and fill in each `match`.
/// The compiler finds every place that needs to know.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub enum Currency {
    Usd,
    Eur,
    Gbp,
    Jpy,
}

impl Currency {
    pub const ALL: [Self; 4] = [Self::Usd, Self::Eur, Self::Gbp, Self::Jpy];

    /// The ISO 4217 alphabetic code.
    pub const fn code(self) -> &'static str {
        match self {
            Self::Usd => "USD",
            Self::Eur => "EUR",
            Self::Gbp => "GBP",
            Self::Jpy => "JPY",
        }
    }

    /// Decimal places in the minor unit: 2 for USD (cents), 0 for JPY.
    /// A fact stored here, not inferred from the code.
    pub const fn exponent(self) -> u8 {
        match self {
            Self::Usd | Self::Eur | Self::Gbp => 2,
            Self::Jpy => 0,
        }
    }

    pub const fn name(self) -> &'static str {
        match self {
            Self::Usd => "US Dollar",
            Self::Eur => "Euro",
            Self::Gbp => "Pound Sterling",
            Self::Jpy => "Yen",
        }
    }
}

impl fmt::Display for Currency {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.code())
    }
}

impl FromStr for Currency {
    type Err = ParseError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::ALL
            .into_iter()
            .find(|c| c.code() == s)
            .ok_or_else(|| ParseError::new("a supported ISO 4217 currency code", s))
    }
}

impl TryFrom<String> for Currency {
    type Error = ParseError;

    fn try_from(s: String) -> Result<Self, Self::Error> {
        s.parse()
    }
}

impl From<Currency> for String {
    fn from(c: Currency) -> String {
        c.code().to_owned()
    }
}

/// Stored as its ISO code in a `char(3)` column.
#[cfg(feature = "sqlx")]
mod pg {
    use sqlx::{
        Decode, Encode, Postgres, Type,
        encode::IsNull,
        error::BoxDynError,
        postgres::{PgArgumentBuffer, PgTypeInfo, PgValueRef},
    };

    use super::Currency;

    impl Type<Postgres> for Currency {
        fn type_info() -> PgTypeInfo {
            <str as Type<Postgres>>::type_info()
        }

        fn compatible(ty: &PgTypeInfo) -> bool {
            <str as Type<Postgres>>::compatible(ty)
        }
    }

    impl Encode<'_, Postgres> for Currency {
        fn encode_by_ref(&self, buf: &mut PgArgumentBuffer) -> Result<IsNull, BoxDynError> {
            <&str as Encode<Postgres>>::encode_by_ref(&self.code(), buf)
        }
    }

    impl Decode<'_, Postgres> for Currency {
        fn decode(value: PgValueRef<'_>) -> Result<Self, BoxDynError> {
            Ok(<&str as Decode<Postgres>>::decode(value)?
                .trim_end()
                .parse()?)
        }
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;

    use super::*;

    #[test]
    fn codes_are_unique_and_well_formed() {
        let codes: HashSet<_> = Currency::ALL.iter().map(|c| c.code()).collect();
        assert_eq!(codes.len(), Currency::ALL.len());
        for c in Currency::ALL {
            assert!(c.code().len() == 3 && c.code().bytes().all(|b| b.is_ascii_uppercase()));
            assert!(c.exponent() <= 4);
        }
    }

    #[test]
    fn matches_iso_4217() {
        assert_eq!(Currency::Usd.exponent(), 2);
        assert_eq!(Currency::Jpy.exponent(), 0);
    }

    #[test]
    fn round_trips_as_its_code() {
        for c in Currency::ALL {
            assert_eq!(c.code().parse::<Currency>().unwrap(), c);
            let json = serde_json::to_string(&c).unwrap();
            assert_eq!(json, format!("\"{}\"", c.code()));
            assert_eq!(serde_json::from_str::<Currency>(&json).unwrap(), c);
        }
    }

    #[test]
    fn rejects_unknown_and_wrongly_cased_codes() {
        for bad in ["XXX", "usd", "Usd", "US", "", "USD "] {
            assert!(bad.parse::<Currency>().is_err(), "{bad:?}");
        }
        assert!(serde_json::from_str::<Currency>("\"usd\"").is_err());
    }
}
