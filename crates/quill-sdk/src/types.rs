use std::{fmt, str::FromStr};

use uuid::Uuid;

#[derive(Debug, thiserror::Error)]
#[error("expected {expected}, got {got:?}")]
pub struct ParseError {
    expected: &'static str,
    got: String,
}

impl ParseError {
    pub(crate) fn new(expected: &'static str, got: &str) -> Self {
        Self {
            expected,
            got: got.to_owned(),
        }
    }
}

/// Defines a `u128` newtype that crosses the wire as a string. TigerBeetle ids
/// and amounts are 128-bit, which JSON numbers (and JavaScript clients) cannot
/// represent. `Display` and `FromStr` define the string form and are written
/// by hand per type.
macro_rules! u128_newtype {
    ($(#[$meta:meta])* $name:ident) => {
        $(#[$meta])*
        #[derive(
            Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash,
            serde::Serialize, serde::Deserialize,
        )]
        #[serde(try_from = "String", into = "String")]
        pub struct $name(u128);

        impl $name {
            pub const fn new(value: u128) -> Self {
                Self(value)
            }

            pub const fn get(self) -> u128 {
                self.0
            }
        }

        impl TryFrom<String> for $name {
            type Error = ParseError;

            fn try_from(s: String) -> Result<Self, Self::Error> {
                s.parse()
            }
        }

        impl From<$name> for String {
            fn from(v: $name) -> String {
                v.to_string()
            }
        }
    };
}

/// Ids are shown as hyphenated UUIDs. The conversion is big-endian, so the
/// text, the Postgres `uuid` column and the TigerBeetle `u128` all sort the
/// same way.
macro_rules! uuid_form {
    ($name:ident) => {
        impl $name {
            pub const fn from_uuid(uuid: Uuid) -> Self {
                Self(uuid.as_u128())
            }

            pub const fn to_uuid(self) -> Uuid {
                Uuid::from_u128(self.0)
            }
        }

        impl fmt::Display for $name {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                self.to_uuid().hyphenated().fmt(f)
            }
        }

        impl FromStr for $name {
            type Err = ParseError;

            fn from_str(s: &str) -> Result<Self, Self::Err> {
                Uuid::parse_str(s)
                    .map(Self::from_uuid)
                    .map_err(|_| ParseError {
                        expected: "a UUID",
                        got: s.to_owned(),
                    })
            }
        }
    };
}

u128_newtype!(
    /// Identifies a ledger account. It is the TigerBeetle account id.
    AccountId
);
uuid_form!(AccountId);

u128_newtype!(
    /// Identifies a transfer. Also its idempotency key at the store.
    TransferId
);
uuid_form!(TransferId);

impl TransferId {
    /// A fresh id, for callers with no id of their own to use. Ids are
    /// time-ordered, so writes stay append-mostly in TigerBeetle's LSM tree, and
    /// unique without any coordination, so any number of services can call this
    /// at once.
    ///
    /// These are TigerBeetle's time-based identifiers (see [`crate::time_based_id`]):
    /// 48 bits of milliseconds since the UNIX epoch above 80 random bits. Within
    /// one process every id is greater than the last, even within a millisecond
    /// or if the clock steps back. The text form is UUID-shaped, but these are not
    /// RFC 9562 UUIDs: they carry no version or variant bits.
    pub fn generate() -> Self {
        Self(crate::time_based_id::id())
    }

    /// An id from a UUID the caller already has, such as a card processor's
    /// transaction token. The same UUID always gives the same id, so a service
    /// can work out the id of an earlier transfer (the pending transfer to
    /// post, say) from the event that refers to it, with no lookup.
    ///
    /// Fails for the two values TigerBeetle reserves: the nil UUID and the
    /// maximum.
    pub fn try_from_uuid(uuid: Uuid) -> Result<Self, ParseError> {
        let id = Self::from_uuid(uuid);
        if id.is_valid() {
            Ok(id)
        } else {
            Err(ParseError::new(
                "a UUID that is neither nil nor all ones",
                &uuid.to_string(),
            ))
        }
    }

    /// Whether TigerBeetle accepts this as a transfer id. It refuses zero and
    /// the maximum; the server rejects those before they reach it.
    pub const fn is_valid(self) -> bool {
        self.0 != 0 && self.0 != u128::MAX
    }
}

u128_newtype!(
    /// A caller-defined 128-bit value stored with a transfer, which can be
    /// filtered on later. Shown as a hyphenated UUID, like ids, so a token that
    /// is a UUID goes in and comes out unchanged. Zero means unset. Quill does
    /// not interpret it: what it holds is the integrator's to track.
    #[derive(Default)]
    UserData128
);
uuid_form!(UserData128);

u128_newtype!(
    /// A quantity in the currency's minor units (cents, fils). Never a float.
    Amount
);

impl fmt::Display for Amount {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.fmt(f)
    }
}

impl FromStr for Amount {
    type Err = ParseError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        s.parse().map(Self).map_err(|_| ParseError {
            expected: "an unsigned 128-bit decimal integer",
            got: s.to_owned(),
        })
    }
}

/// A quantity that can be negative: a balance. Crosses the wire as a decimal
/// string, like [`Amount`].
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, serde::Serialize, serde::Deserialize,
)]
#[serde(try_from = "String", into = "String")]
pub struct SignedAmount(i128);

impl SignedAmount {
    pub const fn new(value: i128) -> Self {
        Self(value)
    }

    pub const fn get(self) -> i128 {
        self.0
    }
}

impl fmt::Display for SignedAmount {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.fmt(f)
    }
}

impl FromStr for SignedAmount {
    type Err = ParseError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        s.parse().map(Self).map_err(|_| ParseError {
            expected: "a signed 128-bit decimal integer",
            got: s.to_owned(),
        })
    }
}

impl TryFrom<String> for SignedAmount {
    type Error = ParseError;

    fn try_from(s: String) -> Result<Self, Self::Error> {
        s.parse()
    }
}

impl From<SignedAmount> for String {
    fn from(v: SignedAmount) -> String {
        v.to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ids_serialize_as_hyphenated_uuid() {
        let id = AccountId::new(0x0123_4567_89ab_cdef_0123_4567_89ab_cdef);
        let json = serde_json::to_string(&id).unwrap();
        assert_eq!(json, "\"01234567-89ab-cdef-0123-456789abcdef\"");
        assert_eq!(serde_json::from_str::<AccountId>(&json).unwrap(), id);
    }

    #[test]
    fn id_text_order_matches_numeric_order() {
        let (a, b) = (AccountId::new(1 << 100), AccountId::new((1 << 100) + 1));
        assert!(a < b && a.to_string() < b.to_string());
        assert!(a.to_uuid() < b.to_uuid());
    }

    #[test]
    fn amount_serializes_as_decimal_string() {
        let amount = Amount::new(u128::MAX);
        let json = serde_json::to_string(&amount).unwrap();
        assert_eq!(json, format!("\"{}\"", u128::MAX));
        assert_eq!(serde_json::from_str::<Amount>(&json).unwrap(), amount);
    }

    #[test]
    fn signed_amount_keeps_its_sign_on_the_wire() {
        let json = serde_json::to_string(&SignedAmount::new(-5)).unwrap();
        assert_eq!(json, "\"-5\"");
        assert_eq!(
            serde_json::from_str::<SignedAmount>(&json).unwrap(),
            SignedAmount::new(-5)
        );
    }

    #[test]
    fn generated_transfer_ids_are_valid_and_sort_by_creation() {
        let ids: Vec<TransferId> = (0..10_000).map(|_| TransferId::generate()).collect();
        assert!(ids.iter().all(|id| id.is_valid()));
        assert!(ids.windows(2).all(|w| w[0] < w[1]), "u128 order");
        assert!(ids.windows(2).all(|w| w[0].to_uuid() < w[1].to_uuid()));
        assert!(ids.windows(2).all(|w| w[0].to_string() < w[1].to_string()));
    }

    #[test]
    fn generated_ids_start_with_the_time_in_milliseconds() {
        let before = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_millis();
        let stamp = TransferId::generate().get() >> 80;
        assert!(
            stamp >= before && stamp < before + 5_000,
            "{stamp} vs {before}"
        );
    }

    #[test]
    fn ids_from_many_threads_are_unique() {
        let threads: Vec<_> = (0..8)
            .map(|_| {
                std::thread::spawn(|| {
                    (0..2_000)
                        .map(|_| TransferId::generate())
                        .collect::<Vec<_>>()
                })
            })
            .collect();
        let mut all: Vec<TransferId> = Vec::new();
        for t in threads {
            let ids = t.join().unwrap();
            assert!(ids.windows(2).all(|w| w[0] < w[1]), "increasing per thread");
            all.extend(ids);
        }
        all.sort();
        assert!(all.windows(2).all(|w| w[0] < w[1]), "no duplicates");
    }

    #[test]
    fn a_uuid_maps_to_the_same_transfer_id_every_time() {
        let token = "198d1132-b34e-4445-a5ca-2e0fe4a55e26";
        let uuid = Uuid::parse_str(token).unwrap();
        let id = TransferId::try_from_uuid(uuid).unwrap();
        assert_eq!(id, TransferId::try_from_uuid(uuid).unwrap());
        assert_eq!(id, token.parse().unwrap());
        assert_eq!(id.to_string(), token);
    }

    #[test]
    fn the_ids_tigerbeetle_reserves_are_refused() {
        assert!(TransferId::try_from_uuid(Uuid::nil()).is_err());
        assert!(TransferId::try_from_uuid(Uuid::max()).is_err());
        assert!(!TransferId::new(0).is_valid());
        assert!(!TransferId::new(u128::MAX).is_valid());
    }

    #[test]
    fn rejects_malformed_input() {
        assert!("abc".parse::<Amount>().is_err());
        assert!("-1".parse::<Amount>().is_err());
        assert!(serde_json::from_str::<Amount>("12").is_err());
        assert!("not-a-uuid".parse::<AccountId>().is_err());
        assert!("12".parse::<TransferId>().is_err());
    }
}
