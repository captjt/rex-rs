//! Serde helpers that the generated [`crate::api`] code is built on.

use serde::{Deserialize, Deserializer, Serialize};
use serde_json::Value;

/// A result or argument object with no fields.
///
/// It decodes from any JSON object, so a newer server that starts returning fields still decodes.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize)]
pub struct Empty {}

impl<'de> Deserialize<'de> for Empty {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        // Accept anything: `{}`, `null`, or an object with fields this crate doesn't know.
        let _ = serde::de::IgnoredAny::deserialize(d)?;
        Ok(Empty {})
    }
}

/// Decodes `null` as the type's default. The server sends `null` for empty lists and maps.
pub fn null_as_default<'de, D, T>(d: D) -> Result<T, D::Error>
where
    D: Deserializer<'de>,
    T: Default + Deserialize<'de>,
{
    Ok(Option::<T>::deserialize(d)?.unwrap_or_default())
}

/// An event as it appears on the wire: a name and a JSON payload.
///
/// Typed event enums keep events they can't decode as a `RawEvent`, with [`RawEvent::error`] set
/// when the name was known but the payload didn't match its schema.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RawEvent {
    /// The event's name, such as `session_created`.
    #[serde(rename = "type")]
    pub name: String,
    /// The event's fields.
    #[serde(default, skip_serializing_if = "Value::is_null")]
    pub payload: Value,
    /// Why a known event didn't decode. `None` for an event this crate doesn't know.
    #[serde(skip)]
    pub error: Option<String>,
}

impl RawEvent {
    /// An event with this name and payload.
    pub fn new(name: impl Into<String>, payload: Value) -> Self {
        Self { name: name.into(), payload, error: None }
    }
}

#[doc(hidden)]
pub fn decode_event<T, E>(name: &str, payload: Value, ok: impl FnOnce(T) -> E, other: impl FnOnce(RawEvent) -> E) -> E
where
    T: serde::de::DeserializeOwned,
{
    // An event without fields may leave out its payload entirely.
    let input = if payload.is_null() { Value::Object(Default::default()) } else { payload.clone() };
    match serde_json::from_value::<T>(input) {
        Ok(v) => ok(v),
        Err(e) => {
            tracing::warn!(event = name, error = %e, "event payload didn't match its schema");
            other(RawEvent { name: name.to_owned(), payload, error: Some(e.to_string()) })
        }
    }
}

/// Declares a string enum that keeps values it doesn't know as `Unknown`, so a newer server's
/// values never fail to decode.
macro_rules! string_enum {
    (
        $(#[$meta:meta])*
        pub enum $name:ident { $($variant:ident => $value:literal,)* }
    ) => {
        $(#[$meta])*
        #[derive(Debug, Clone, PartialEq, Eq, Hash)]
        pub enum $name {
            $(
                #[doc = concat!("`", $value, "`")]
                $variant,
            )*
            /// A value this crate doesn't know, such as one a newer server added.
            Unknown(String),
        }

        impl $name {
            /// The value as it appears on the wire.
            pub fn as_str(&self) -> &str {
                match self {
                    $(Self::$variant => $value,)*
                    Self::Unknown(s) => s,
                }
            }
        }

        impl From<&str> for $name {
            fn from(s: &str) -> Self {
                match s {
                    $($value => Self::$variant,)*
                    other => Self::Unknown(other.to_owned()),
                }
            }
        }

        impl std::fmt::Display for $name {
            fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str(self.as_str())
            }
        }

        impl serde::Serialize for $name {
            fn serialize<S: serde::Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
                s.serialize_str(self.as_str())
            }
        }

        impl<'de> serde::Deserialize<'de> for $name {
            fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
                let s = <std::borrow::Cow<'de, str>>::deserialize(d)?;
                Ok(Self::from(s.as_ref()))
            }
        }
    };
}
pub(crate) use string_enum;

#[cfg(test)]
mod tests {
    use super::*;

    string_enum! {
        /// Test enum.
        pub enum Color { Red => "red", DarkBlue => "dark_blue", }
    }

    #[test]
    fn string_enum_round_trips_and_keeps_unknown_values() {
        assert_eq!(serde_json::to_value(Color::DarkBlue).unwrap(), "dark_blue");
        assert_eq!(serde_json::from_value::<Color>("red".into()).unwrap(), Color::Red);
        let unknown: Color = serde_json::from_value("ultraviolet".into()).unwrap();
        assert_eq!(unknown, Color::Unknown("ultraviolet".into()));
        assert_eq!(serde_json::to_value(&unknown).unwrap(), "ultraviolet");
    }

    #[test]
    fn empty_accepts_anything() {
        for v in [serde_json::json!({}), serde_json::json!(null), serde_json::json!({"new": 1})] {
            serde_json::from_value::<Empty>(v).unwrap();
        }
        assert_eq!(serde_json::to_value(Empty {}).unwrap(), serde_json::json!({}));
    }
}
