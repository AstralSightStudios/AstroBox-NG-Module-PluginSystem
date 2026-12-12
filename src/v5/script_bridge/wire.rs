//! JSON transport for WIT values. Byte lists and 64-bit integers are tagged so
//! bindings preserve binary data and the full integer range in both languages.

use anyhow::{Context, Result, bail, ensure};
use base64::{Engine as _, engine::general_purpose::STANDARD};
use serde_json::{Map, Value, json};

pub(in crate::v5) trait Wire: Sized {
    fn encode(self) -> Result<Value>;
    fn decode(value: Value) -> Result<Self>;

    fn encode_list(values: Vec<Self>) -> Result<Value> {
        Ok(Value::Array(
            values
                .into_iter()
                .map(Self::encode)
                .collect::<Result<_>>()?,
        ))
    }

    fn decode_list(value: Value) -> Result<Vec<Self>> {
        let Value::Array(values) = value else {
            bail!("expected a list");
        };
        values.into_iter().map(Self::decode).collect()
    }
}

pub(in crate::v5) fn encode<T: Wire>(value: T) -> Result<Value> {
    value.encode()
}
pub(in crate::v5) fn decode<T: Wire>(value: Value) -> Result<T> {
    T::decode(value)
}

pub(in crate::v5) fn host_error<T: Wire>(error: T) -> anyhow::Error {
    match encode(error) {
        Ok(Value::String(message)) => anyhow::Error::msg(message),
        Ok(value) => anyhow::anyhow!("WIT host error: {value}"),
        Err(err) => err,
    }
}

pub(in crate::v5) fn object(value: Value) -> Result<Map<String, Value>> {
    let Value::Object(fields) = value else {
        bail!("expected an object");
    };
    Ok(fields)
}

pub(in crate::v5) fn no_extra_fields(fields: &Map<String, Value>) -> Result<()> {
    if let Some(name) = fields.keys().next() {
        bail!("unknown WIT field {name}");
    }
    Ok(())
}

pub(in crate::v5) fn tagged(tag: &str, data: Option<Value>) -> Value {
    let mut object = Map::new();
    object.insert("tag".into(), tag.into());
    if let Some(data) = data {
        object.insert("val".into(), data);
    }
    Value::Object(object)
}

pub(in crate::v5) fn variant(value: Value) -> Result<(String, Option<Value>)> {
    let mut fields = object(value)?;
    let tag = String::decode(fields.remove("tag").context("missing variant tag")?)?;
    let data = fields.remove("val");
    no_extra_fields(&fields)?;
    Ok((tag, data))
}

fn take_tag(value: Value, key: &str) -> Result<String> {
    let mut fields = object(value)?;
    let data = String::decode(
        fields
            .remove(key)
            .with_context(|| format!("missing {key} tag"))?,
    )?;
    no_extra_fields(&fields)?;
    Ok(data)
}

impl Wire for () {
    fn encode(self) -> Result<Value> {
        Ok(Value::Null)
    }
    fn decode(value: Value) -> Result<Self> {
        ensure!(value.is_null(), "expected null");
        Ok(())
    }
}

impl Wire for bool {
    fn encode(self) -> Result<Value> {
        Ok(Value::Bool(self))
    }
    fn decode(value: Value) -> Result<Self> {
        value.as_bool().context("expected a boolean")
    }
}

impl Wire for String {
    fn encode(self) -> Result<Value> {
        Ok(Value::String(self))
    }
    fn decode(value: Value) -> Result<Self> {
        let Value::String(s) = value else {
            bail!("expected a string");
        };
        Ok(s)
    }
}

impl Wire for char {
    fn encode(self) -> Result<Value> {
        self.to_string().encode()
    }
    fn decode(value: Value) -> Result<Self> {
        let text = String::decode(value)?;
        let mut chars = text.chars();
        let ch = chars.next().context("expected a Unicode scalar")?;
        ensure!(chars.next().is_none(), "expected one Unicode scalar");
        Ok(ch)
    }
}

macro_rules! small_int {
    ($($ty:ty),*) => { $(impl Wire for $ty {
        fn encode(self) -> Result<Value> { Ok(json!(self)) }
        fn decode(value: Value) -> Result<Self> {
            let number = value.as_i64().context("expected an integer")?;
            Self::try_from(number).context("integer outside WIT range")
        }
    })* };
}
small_int!(u16, u32, i8, i16, i32);

impl Wire for u8 {
    fn encode(self) -> Result<Value> {
        Ok(json!(self))
    }
    fn decode(value: Value) -> Result<Self> {
        Self::try_from(value.as_u64().context("expected an unsigned byte")?)
            .context("byte outside WIT range")
    }
    fn encode_list(values: Vec<Self>) -> Result<Value> {
        Ok(json!({"$bytes": STANDARD.encode(values)}))
    }
    fn decode_list(value: Value) -> Result<Vec<Self>> {
        // Keep arrays convenient for manually calling small WIT byte arguments.
        if let Value::Array(values) = value {
            return values.into_iter().map(Self::decode).collect();
        }
        STANDARD
            .decode(take_tag(value, "$bytes")?)
            .context("invalid WIT byte list base64")
    }
}

const MAX_SAFE: u64 = 9_007_199_254_740_991;
impl Wire for u64 {
    fn encode(self) -> Result<Value> {
        Ok(json!({"$int": self.to_string()}))
    }
    fn decode(value: Value) -> Result<Self> {
        if let Some(n) = value.as_u64() {
            ensure!(n <= MAX_SAFE, "encode large integers with the $int tag");
            return Ok(n);
        }
        take_tag(value, "$int")?.parse().context("invalid WIT u64")
    }
}
impl Wire for i64 {
    fn encode(self) -> Result<Value> {
        Ok(json!({"$int": self.to_string()}))
    }
    fn decode(value: Value) -> Result<Self> {
        if let Some(n) = value.as_i64() {
            ensure!(
                n.unsigned_abs() <= MAX_SAFE,
                "encode large integers with the $int tag"
            );
            return Ok(n);
        }
        take_tag(value, "$int")?.parse().context("invalid WIT s64")
    }
}

macro_rules! float {
    ($($ty:ty),*) => { $(impl Wire for $ty {
        fn encode(self) -> Result<Value> {
            ensure!(self.is_finite(), "non-finite WIT float cannot be encoded as JSON");
            Ok(json!(self))
        }
        fn decode(value: Value) -> Result<Self> {
            let result = value.as_f64().context("expected a number")? as Self;
            ensure!(result.is_finite(), "float outside WIT range");
            Ok(result)
        }
    })* };
}
float!(f32, f64);

impl<T: Wire> Wire for Vec<T> {
    fn encode(self) -> Result<Value> {
        T::encode_list(self)
    }
    fn decode(value: Value) -> Result<Self> {
        T::decode_list(value)
    }
}
impl<T: Wire> Wire for Option<T> {
    fn encode(self) -> Result<Value> {
        self.map_or(Ok(Value::Null), T::encode)
    }
    fn decode(value: Value) -> Result<Self> {
        if value.is_null() {
            Ok(None)
        } else {
            T::decode(value).map(Some)
        }
    }
}
impl<T: Wire, E: Wire> Wire for std::result::Result<T, E> {
    fn encode(self) -> Result<Value> {
        match self {
            Ok(v) => Ok(tagged("ok", Some(v.encode()?))),
            Err(e) => Ok(tagged("err", Some(e.encode()?))),
        }
    }
    fn decode(value: Value) -> Result<Self> {
        let (tag, data) = variant(value)?;
        let data = data.unwrap_or(Value::Null);
        match tag.as_str() {
            "ok" => Ok(Ok(T::decode(data)?)),
            "err" => Ok(Err(E::decode(data)?)),
            _ => bail!("invalid WIT result tag"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn integers_survive_the_full_range_and_reject_lossy_inputs() {
        assert_eq!(decode::<u64>(encode(u64::MAX).unwrap()).unwrap(), u64::MAX);
        assert_eq!(decode::<i64>(encode(i64::MIN).unwrap()).unwrap(), i64::MIN);
        assert!(decode::<u64>(json!(MAX_SAFE + 1)).is_err());
        assert!(decode::<u8>(json!(256)).is_err());
    }
}
