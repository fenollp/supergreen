//! Keys of TOML settings we don't know of: warned about, not denied, as cargo does with its
//! "unused manifest key". So settings that newer versions know of don't fail older ones.

use std::{collections::BTreeSet, fmt};

use serde::{
    Deserialize, Deserializer,
    de::{IgnoredAny, MapAccess, Visitor},
};

/// To be `#[serde(flatten, skip_serializing)]`, last in a struct of settings.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct Unused(BTreeSet<String>);

impl<'de> Deserialize<'de> for Unused {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct Keys;

        impl<'de> Visitor<'de> for Keys {
            type Value = Unused;

            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("a table")
            }

            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Unused, A::Error> {
                let mut keys = BTreeSet::new();
                while let Some((key, IgnoredAny)) = map.next_entry::<String, IgnoredAny>()? {
                    let _ = keys.insert(key);
                }
                Ok(Unused(keys))
            }
        }

        deserializer.deserialize_map(Keys)
    }
}

impl Unused {
    /// Each key as dotted TOML keys, under `prefix` (eg. `"add."`, or empty).
    pub(crate) fn keys(&self, prefix: &str) -> impl Iterator<Item = String> {
        self.0.iter().map(move |key| format!("{prefix}{}", toml_key(key)))
    }
}

/// As written in TOML: bare when possible, else quoted.
#[must_use]
pub(crate) fn toml_key(key: &str) -> String {
    let bare = |c: char| c.is_ascii_alphanumeric() || c == '-' || c == '_';
    if !key.is_empty() && key.chars().all(bare) { key.to_owned() } else { format!("{key:?}") }
}

#[cfg(test)]
mod tests {
    use serde::Deserialize;

    use super::Unused;

    #[derive(Deserialize)]
    struct Settings {
        #[expect(unused)]
        known: Option<bool>,
        #[serde(flatten)]
        unused: Unused,
    }

    #[test]
    fn are_only_the_unknown_keys() {
        let settings: Settings = toml::from_str(
            r#"
known = true
nope = 1
'a@1' = { b = 2 }
[later]
c = [3]
"#,
        )
        .unwrap();
        let keys: Vec<_> = settings.unused.keys("x.").collect();
        assert_eq!(keys, ["x.\"a@1\"", "x.later", "x.nope"]);
    }

    #[test]
    fn known_keys_still_get_checked() {
        assert!(toml::from_str::<Settings>("known = 1\nnope = 1").is_err());
    }
}
