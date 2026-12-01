//! Serde for instants: `#[serde(with = "…::timestamp")]` on an
//! `OffsetDateTime`, and `…::timestamp::option` on an optional one.
//!
//! A format people read gets the instant as RFC 3339 text. Sinomo Object
//! stores it as its timestamp, eight bytes of nanoseconds since the Unix
//! epoch, and reads it back without parsing text. An instant outside what
//! those nanoseconds hold is stored as its text. Sinomo Object keeps the
//! instant and not its offset from UTC: a value reads back in UTC.

use serde::de::Visitor;
use serde::{Deserializer, Serialize, Serializer};
use sinomo_object::serde_ext::TIMESTAMP_NEWTYPE;
use time::OffsetDateTime;
use time::format_description::well_known::Rfc3339;

/// The instant as its serializer takes it: nanoseconds for a format that is
/// not read by people, RFC 3339 text for one that is.
struct Stored<'a>(&'a OffsetDateTime);

impl Serialize for Stored<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        if !serializer.is_human_readable()
            && let Ok(nanoseconds) = i64::try_from(self.0.unix_timestamp_nanos())
        {
            return serializer.serialize_i64(nanoseconds);
        }
        time::serde::rfc3339::serialize(self.0, serializer)
    }
}

pub fn serialize<S: Serializer>(value: &OffsetDateTime, serializer: S) -> Result<S::Ok, S::Error> {
    serializer.serialize_newtype_struct(TIMESTAMP_NEWTYPE, &Stored(value))
}

struct InstantVisitor;

impl<'de> Visitor<'de> for InstantVisitor {
    type Value = OffsetDateTime;

    fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("an RFC 3339 timestamp")
    }

    fn visit_i64<E: serde::de::Error>(self, nanoseconds: i64) -> Result<OffsetDateTime, E> {
        OffsetDateTime::from_unix_timestamp_nanos(i128::from(nanoseconds)).map_err(E::custom)
    }

    fn visit_str<E: serde::de::Error>(self, text: &str) -> Result<OffsetDateTime, E> {
        OffsetDateTime::parse(text, &Rfc3339).map_err(E::custom)
    }

    fn visit_newtype_struct<D: Deserializer<'de>>(
        self,
        deserializer: D,
    ) -> Result<OffsetDateTime, D::Error> {
        deserializer.deserialize_str(self)
    }
}

pub fn deserialize<'de, D: Deserializer<'de>>(deserializer: D) -> Result<OffsetDateTime, D::Error> {
    deserializer.deserialize_newtype_struct(TIMESTAMP_NEWTYPE, InstantVisitor)
}

/// Serde for an optional instant.
pub mod option {
    use super::{InstantVisitor, Stored, TIMESTAMP_NEWTYPE};
    use serde::de::Visitor;
    use serde::{Deserializer, Serialize, Serializer};
    use time::OffsetDateTime;

    struct Present<'a>(&'a OffsetDateTime);

    impl Serialize for Present<'_> {
        fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
            serializer.serialize_newtype_struct(TIMESTAMP_NEWTYPE, &Stored(self.0))
        }
    }

    pub fn serialize<S: Serializer>(
        value: &Option<OffsetDateTime>,
        serializer: S,
    ) -> Result<S::Ok, S::Error> {
        value.as_ref().map(Present).serialize(serializer)
    }

    struct OptionVisitor;

    impl<'de> Visitor<'de> for OptionVisitor {
        type Value = Option<OffsetDateTime>;

        fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            formatter.write_str("an optional RFC 3339 timestamp")
        }

        fn visit_none<E>(self) -> Result<Self::Value, E> {
            Ok(None)
        }

        fn visit_unit<E>(self) -> Result<Self::Value, E> {
            Ok(None)
        }

        fn visit_some<D: Deserializer<'de>>(
            self,
            deserializer: D,
        ) -> Result<Self::Value, D::Error> {
            deserializer
                .deserialize_newtype_struct(TIMESTAMP_NEWTYPE, InstantVisitor)
                .map(Some)
        }
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(
        deserializer: D,
    ) -> Result<Option<OffsetDateTime>, D::Error> {
        deserializer.deserialize_option(OptionVisitor)
    }
}

#[cfg(test)]
mod tests {
    use serde::{Deserialize, Serialize};
    use sinomo_object::serde_ext::{from_bytes, to_bytes};
    use sinomo_object::{LengthMode, tag};
    use time::OffsetDateTime;
    use time::format_description::well_known::Rfc3339;

    fn instant(text: &str) -> OffsetDateTime {
        OffsetDateTime::parse(text, &Rfc3339).expect("an RFC 3339 timestamp")
    }

    #[derive(Debug, PartialEq, Serialize, Deserialize)]
    struct Stamped {
        #[serde(with = "crate::timestamp")]
        at: OffsetDateTime,
        #[serde(with = "crate::timestamp::option")]
        seen: Option<OffsetDateTime>,
        #[serde(default, with = "crate::timestamp::option")]
        gone: Option<OffsetDateTime>,
    }

    #[derive(Debug, PartialEq, Serialize, Deserialize)]
    struct Wrapped {
        version: u8,
        #[serde(flatten)]
        stamped: Stamped,
    }

    fn stamped() -> Stamped {
        Stamped {
            at: instant("2026-08-01T12:30:45.123456789Z"),
            seen: Some(instant("1969-12-31T23:59:59.5Z")),
            gone: None,
        }
    }

    #[test]
    fn text_formats_keep_rfc_3339() {
        let json = serde_json::to_string(&stamped()).expect("serialize");
        assert_eq!(
            json,
            r#"{"at":"2026-08-01T12:30:45.123456789Z","seen":"1969-12-31T23:59:59.5Z","gone":null}"#
        );
        assert_eq!(
            serde_json::from_str::<Stamped>(&json).expect("deserialize"),
            stamped()
        );
        // A field that is left out is absent.
        let partial = r#"{"at":"2026-08-01T12:30:45.123456789Z","seen":null}"#;
        assert_eq!(
            serde_json::from_str::<Stamped>(partial)
                .expect("deserialize")
                .gone,
            None
        );
    }

    #[test]
    fn sinomo_object_stores_the_instant_in_eight_bytes() {
        let value = stamped();
        let bytes = to_bytes(&value, 1, LengthMode::U16).expect("encode");
        let nanoseconds = i64::try_from(value.at.unix_timestamp_nanos()).expect("in range");
        let mut expected = vec![tag::TIMESTAMP];
        expected.extend_from_slice(&nanoseconds.to_le_bytes());
        assert!(bytes.windows(9).any(|window| window == expected));
        assert_eq!(from_bytes::<Stamped>(&bytes).expect("decode"), value);
        // A value read through a buffer takes the instant from its text.
        let wrapped = Wrapped {
            version: 1,
            stamped: stamped(),
        };
        let bytes = to_bytes(&wrapped, 1, LengthMode::U16).expect("encode");
        assert_eq!(from_bytes::<Wrapped>(&bytes).expect("decode"), wrapped);
    }

    #[test]
    fn an_offset_is_not_kept_and_the_instant_is() {
        #[derive(Debug, PartialEq, Serialize, Deserialize)]
        struct One {
            #[serde(with = "crate::timestamp")]
            at: OffsetDateTime,
        }
        let local = One {
            at: instant("2026-08-01T14:30:45+02:00"),
        };
        let bytes = to_bytes(&local, 1, LengthMode::U16).expect("encode");
        let read: One = from_bytes(&bytes).expect("decode");
        assert_eq!(read, local);
        assert!(read.at.offset().is_utc());
        // An instant that nanoseconds since the epoch do not hold is stored
        // as its text.
        let far = One {
            at: instant("9000-01-01T00:00:00Z"),
        };
        let bytes = to_bytes(&far, 1, LengthMode::U16).expect("encode");
        assert!(bytes.windows(4).any(|window| window == b"9000"));
        assert_eq!(from_bytes::<One>(&bytes).expect("decode"), far);
    }
}
