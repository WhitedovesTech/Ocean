use std::fmt;

use serde::{Deserialize, Deserializer, Serialize, Serializer, de, de::DeserializeOwned};

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub enum Opt<T> {
    #[default]
    Absent,
    Present(T),
}

impl<T> Opt<T> {
    pub fn is_absent(&self) -> bool {
        matches!(self, Self::Absent)
    }

    pub fn as_ref(&self) -> Opt<&T> {
        match self {
            Self::Absent => Opt::Absent,
            Self::Present(value) => Opt::Present(value),
        }
    }
}

impl<T: Serialize> Serialize for Opt<T> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match self {
            Self::Absent => serializer.serialize_none(),
            Self::Present(value) => value.serialize(serializer),
        }
    }
}

impl<'de, T: Deserialize<'de>> Deserialize<'de> for Opt<T> {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        T::deserialize(deserializer).map(Self::Present)
    }
}

/// Distinguishes explicit `null` from a missing struct key (unlike `Option<T>`,
/// which `serde_derive` treats as missing-field-defaulted).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Nullable<T> {
    Null,
    Value(T),
}

impl<T: Serialize> Serialize for Nullable<T> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match self {
            Self::Null => serializer.serialize_none(),
            Self::Value(value) => value.serialize(serializer),
        }
    }
}

impl<'de, T: DeserializeOwned> Deserialize<'de> for Nullable<T> {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        match serde_json::Value::deserialize(deserializer)? {
            serde_json::Value::Null => Ok(Self::Null),
            other => serde_json::from_value(other)
                .map(Self::Value)
                .map_err(de::Error::custom),
        }
    }
}

/// Three-state patch field distinguishing absent key, explicit `null`, and value.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub enum OptNullable<T> {
    #[default]
    Absent,
    Null,
    Value(T),
}

impl<T> OptNullable<T> {
    pub fn is_absent(&self) -> bool {
        matches!(self, Self::Absent)
    }
}

impl<T: Serialize> Serialize for OptNullable<T> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match self {
            Self::Absent | Self::Null => serializer.serialize_none(),
            Self::Value(value) => value.serialize(serializer),
        }
    }
}

impl<'de, T: DeserializeOwned> Deserialize<'de> for OptNullable<T> {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        match serde_json::Value::deserialize(deserializer)? {
            serde_json::Value::Null => Ok(Self::Null),
            other => serde_json::from_value(other)
                .map(Self::Value)
                .map_err(de::Error::custom),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NonEmptyVec<T>(pub Vec<T>);

impl<T: Serialize> Serialize for NonEmptyVec<T> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        self.0.serialize(serializer)
    }
}

impl<'de, T: Deserialize<'de>> Deserialize<'de> for NonEmptyVec<T> {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let items = Vec::<T>::deserialize(deserializer)?;
        if items.is_empty() {
            return Err(de::Error::custom("expected a non-empty array"));
        }
        Ok(Self(items))
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct UnitVoid;

impl Serialize for UnitVoid {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_unit()
    }
}

impl<'de> Deserialize<'de> for UnitVoid {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        <()>::deserialize(deserializer).map(|()| Self)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Never {}

impl Serialize for Never {
    fn serialize<S: Serializer>(&self, _serializer: S) -> Result<S::Ok, S::Error> {
        match *self {}
    }
}

impl<'de> Deserialize<'de> for Never {
    fn deserialize<D: Deserializer<'de>>(_deserializer: D) -> Result<Self, D::Error> {
        Err(de::Error::custom("expected never (no valid value)"))
    }
}

/// Wire literal string matching `"script.<string>.run"`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScriptRunCommand(pub String);

impl Serialize for ScriptRunCommand {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&self.0)
    }
}

impl<'de> Deserialize<'de> for ScriptRunCommand {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let value = String::deserialize(deserializer)?;
        if value.starts_with("script.") && value.ends_with(".run") && value.len() >= 11 {
            Ok(Self(value))
        } else {
            Err(de::Error::custom(format!(
                "expected template literal matching script.<string>.run, got {value:?}"
            )))
        }
    }
}

impl fmt::Display for ScriptRunCommand {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// `Schema.Literal`: a type that decodes from its one value and no other.
macro_rules! literal {
    ($name:ident, $value:literal) => {
        #[derive(Debug, Clone, Copy, PartialEq, Eq)]
        pub struct $name;

        impl serde::Serialize for $name {
            fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
                serde::Serialize::serialize(&serde_json::json!($value), serializer)
            }
        }

        impl<'de> serde::Deserialize<'de> for $name {
            fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
                let found = <serde_json::Value as serde::Deserialize>::deserialize(deserializer)?;
                if crate::contract_fields::same_literal(&found, &serde_json::json!($value)) {
                    return Ok(Self);
                }
                Err(serde::de::Error::custom(concat!(
                    "expected ",
                    stringify!($value)
                )))
            }
        }
    };
}

pub(crate) use literal;

/// JSON has one number type, so `1.0` is the literal `1`.
pub(crate) fn same_literal(found: &serde_json::Value, expected: &serde_json::Value) -> bool {
    found == expected || found.as_f64().is_some_and(|n| expected.as_f64() == Some(n))
}
