
/// Serde helpers that accept either a JSON number or a numeric string.
/// MCP tool calls from form UIs often serialize every field as a string.
pub mod de {
    use serde::de::{self, Visitor};

    macro_rules! coerce_opt {
        ($fn_name:ident, $ty:ty, $visit_u64:expr, $visit_f64:expr) => {
            pub fn $fn_name<'de, D>(d: D) -> Result<Option<$ty>, D::Error>
            where
                D: de::Deserializer<'de>,
            {
                struct V;
                impl<'de> Visitor<'de> for V {
                    type Value = Option<$ty>;
                    fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
                        write!(f, "number or numeric string")
                    }
                    fn visit_u64<E: de::Error>(self, v: u64) -> Result<Self::Value, E> {
                        Ok(Some($visit_u64(v)))
                    }
                    fn visit_i64<E: de::Error>(self, v: i64) -> Result<Self::Value, E> {
                        Ok(Some($visit_u64(v as u64)))
                    }
                    fn visit_f64<E: de::Error>(self, v: f64) -> Result<Self::Value, E> {
                        Ok(Some($visit_f64(v)))
                    }
                    fn visit_str<E: de::Error>(self, v: &str) -> Result<Self::Value, E> {
                        if v.is_empty() { return Ok(None); }
                        v.parse::<$ty>().map(Some).map_err(E::custom)
                    }
                    fn visit_none<E: de::Error>(self) -> Result<Self::Value, E> { Ok(None) }
                    fn visit_unit<E: de::Error>(self) -> Result<Self::Value, E> { Ok(None) }
                }
                d.deserialize_any(V)
            }
        };
    }

    coerce_opt!(opt_u32, u32, |v: u64| v as u32, |v: f64| v as u32);
    coerce_opt!(opt_usize, usize, |v: u64| v as usize, |v: f64| v as usize);
    coerce_opt!(opt_f32, f32, |v: u64| v as f32, |v: f64| v as f32);

    macro_rules! coerce_plain {
        ($fn_name:ident, $ty:ty, $visit_u64:expr, $visit_f64:expr) => {
            pub fn $fn_name<'de, D>(d: D) -> Result<$ty, D::Error>
            where
                D: de::Deserializer<'de>,
            {
                struct V;
                impl<'de> Visitor<'de> for V {
                    type Value = $ty;
                    fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
                        write!(f, "number or numeric string")
                    }
                    fn visit_u64<E: de::Error>(self, v: u64) -> Result<Self::Value, E> {
                        Ok($visit_u64(v))
                    }
                    fn visit_i64<E: de::Error>(self, v: i64) -> Result<Self::Value, E> {
                        Ok($visit_u64(v as u64))
                    }
                    fn visit_f64<E: de::Error>(self, v: f64) -> Result<Self::Value, E> {
                        Ok($visit_f64(v))
                    }
                    fn visit_str<E: de::Error>(self, v: &str) -> Result<Self::Value, E> {
                        v.parse::<$ty>().map_err(E::custom)
                    }
                }
                d.deserialize_any(V)
            }
        };
    }

    coerce_plain!(u32_or_str,   u32,   |v: u64| v as u32,   |v: f64| v as u32);
}
