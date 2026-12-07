//! Raw arguments for a fixture tool that reads its arguments as a JSON value.
//!
//! The gateway refuses every argument key outside a tool's `properties`, even for an
//! empty input schema, so a fixture that takes `serde_json::Value` must publish the keys
//! its tests send.

/// Declares `$name`, a fixture tool's raw arguments: it deserializes as the caller's JSON
/// value unchanged and publishes `{"type": "object", "properties": {<key>: {}, ...}}`, so
/// the listed keys pass the gateway's argument check with any value.
macro_rules! fixture_args {
    ($vis:vis $name:ident { $($key:literal),* $(,)? }) => {
        #[derive(::serde::Deserialize)]
        #[serde(transparent)]
        $vis struct $name($vis ::serde_json::Value);

        impl ::schemars::JsonSchema for $name {
            fn schema_name() -> ::std::borrow::Cow<'static, str> {
                stringify!($name).into()
            }

            fn json_schema(_: &mut ::schemars::SchemaGenerator) -> ::schemars::Schema {
                ::schemars::json_schema!({
                    "type": "object",
                    "properties": { $($key: {}),* },
                })
            }
        }
    };
}

pub(crate) use fixture_args;
