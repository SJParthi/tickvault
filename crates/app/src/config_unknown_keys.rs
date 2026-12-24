//! Names the settings nothing reads.
//!
//! No config struct refuses an unknown key, so a misspelt one
//! (`max_daily_loss_percnt`) was dropped without a word and the app ran on
//! the default or on `config/base.toml`'s value, while the file still read as
//! if the setting were on. [`load_checked`] loads the settings as
//! before, then walks the merged files through the same structs a second time
//! and writes ONE coded error line naming every key they skipped. It only
//! reports: a leftover key must not stop the live capture from starting.
//!
//! The walk follows the structs' own `Deserialize`, so a new field, alias or
//! section needs no list here. Boot only, O(keys).
//!
//! # Honest limits
//!
//! - A whole unknown section is named once, not key by key.
//! - Keys a map takes freely (`aliases`) are never unknown.
//! - The value the app fell back to is not shown.
//! - Log only: no filter or alarm reads this line.

use std::cell::RefCell;

use figment::Figment;
use figment::value::{Empty, Value};
use serde::de::value::{Error, MapAccessDeserializer, MapDeserializer, SeqDeserializer};
use serde::de::{DeserializeOwned, Deserializer, Error as _, IntoDeserializer, Visitor};
use tickvault_common::config::ApplicationConfig;
use tickvault_common::error_code::ErrorCode;
use tracing::{error, warn};

/// Loads the app's settings and logs the keys no struct reads.
///
/// # Errors
/// The files do not hold the app's settings, as before.
pub fn load_checked(layered: &Figment) -> anyhow::Result<ApplicationConfig> {
    let config: ApplicationConfig = layered.extract()?;
    match unknown_keys::<ApplicationConfig>(layered) {
        Ok(keys) if keys.is_empty() => {}
        Ok(keys) => error!(
            code = ErrorCode::OmsGapDryRunSafety.code_str(),
            source = "config_unknown_keys",
            count = keys.len(),
            keys = %keys.join(", "),
            "settings no part of the app reads: each is ignored, so the default or the base \
             value is in force; check the spelling, or delete the key"
        ),
        Err(reason) => warn!(
            %reason,
            "the settings could not be checked for unknown keys; they loaded normally"
        ),
    }
    Ok(config)
}

/// Every key of the merged files `T` has no field for, as `section.key`.
fn unknown_keys<T: DeserializeOwned>(layered: &Figment) -> Result<Vec<String>, String> {
    let merged = layered.find_value("").map_err(|e| e.to_string())?;
    let skipped = RefCell::new(Vec::new());
    <T as serde::Deserialize>::deserialize(Walk {
        value: &merged,
        path: String::new(),
        skipped: &skipped,
    })
    .map_err(|e| e.to_string())?;
    let mut keys = skipped.into_inner();
    keys.sort_unstable();
    keys.dedup();
    Ok(keys)
}

/// One value on the way down. A struct asks for the value of a key it does not
/// know through `deserialize_ignored_any`, which is where the key is noted.
struct Walk<'a> {
    value: &'a Value,
    path: String,
    skipped: &'a RefCell<Vec<String>>,
}

impl<'a> Walk<'a> {
    fn child(&self, value: &'a Value, path: String) -> Self {
        Walk {
            value,
            path,
            skipped: self.skipped,
        }
    }

    fn entries(&self, map: &'a figment::value::Dict) -> impl Iterator<Item = (&'a str, Walk<'a>)> {
        map.iter().map(move |(key, value)| {
            let path = if self.path.is_empty() {
                key.clone()
            } else {
                format!("{}.{key}", self.path)
            };
            (key.as_str(), self.child(value, path))
        })
    }
}

impl IntoDeserializer<'_, Error> for Walk<'_> {
    type Deserializer = Self;

    fn into_deserializer(self) -> Self {
        self
    }
}

impl<'de> Deserializer<'de> for Walk<'_> {
    type Error = Error;

    fn deserialize_any<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, Error> {
        match self.value {
            Value::String(_, s) => visitor.visit_str(s),
            Value::Char(_, c) => visitor.visit_char(*c),
            Value::Bool(_, b) => visitor.visit_bool(*b),
            Value::Num(_, n) => n.deserialize_any(visitor).map_err(Error::custom),
            Value::Empty(_, Empty::None) => visitor.visit_none(),
            Value::Empty(_, Empty::Unit) => visitor.visit_unit(),
            Value::Dict(_, map) => visitor.visit_map(MapDeserializer::new(self.entries(map))),
            Value::Array(_, items) => visitor.visit_seq(SeqDeserializer::new(
                items
                    .iter()
                    .enumerate()
                    .map(|(i, item)| self.child(item, format!("{}[{i}]", self.path))),
            )),
        }
    }

    fn deserialize_ignored_any<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, Error> {
        self.skipped.borrow_mut().push(self.path);
        visitor.visit_unit()
    }

    fn deserialize_option<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, Error> {
        match self.value {
            Value::Empty(..) => visitor.visit_none(),
            _ => visitor.visit_some(self),
        }
    }

    fn deserialize_newtype_struct<V: Visitor<'de>>(
        self,
        _name: &'static str,
        visitor: V,
    ) -> Result<V::Value, Error> {
        visitor.visit_newtype_struct(self)
    }

    fn deserialize_enum<V: Visitor<'de>>(
        self,
        _name: &'static str,
        _variants: &'static [&'static str],
        visitor: V,
    ) -> Result<V::Value, Error> {
        match self.value {
            Value::String(_, s) => visitor.visit_enum(s.as_str().into_deserializer()),
            Value::Dict(_, map) => visitor.visit_enum(MapAccessDeserializer::new(
                MapDeserializer::new(self.entries(map)),
            )),
            _ => self.deserialize_any(visitor),
        }
    }

    serde::forward_to_deserialize_any! {
        bool i8 i16 i32 i64 i128 u8 u16 u32 u64 u128 f32 f64 char str string
        bytes byte_buf unit unit_struct seq tuple tuple_struct map struct
        identifier
    }
}

#[cfg(test)]
mod tests {
    use std::io::Write;
    use std::sync::{Arc, Mutex};

    use figment::providers::{Format, Toml};

    use super::*;
    use crate::boot_helpers::layered_config_figment;

    #[derive(Clone, Default)]
    struct Captured(Arc<Mutex<Vec<u8>>>);

    impl Write for Captured {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            self.0.lock().expect("log").extend_from_slice(bytes);
            Ok(bytes.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    /// Loads `layered` and returns the settings with what was logged.
    fn load(layered: &Figment) -> (anyhow::Result<ApplicationConfig>, String) {
        let log = Captured::default();
        let sink = log.clone();
        let subscriber = tracing_subscriber::fmt()
            .with_writer(move || sink.clone())
            .with_ansi(false)
            .finish();
        let loaded = tracing::subscriber::with_default(subscriber, || load_checked(layered));
        let text = String::from_utf8(log.0.lock().expect("log").clone()).expect("utf8");
        (loaded, text)
    }

    /// The tracked files hold no key the app ignores, so a clean start logs
    /// nothing here and the line always means something.
    #[test]
    fn test_load_checked_is_quiet_on_the_tracked_files() {
        for env in ["prod", "dev"] {
            let layered = layered_config_figment(env);
            assert_eq!(
                unknown_keys::<ApplicationConfig>(&layered),
                Ok(Vec::new()),
                "{env}"
            );
            let (loaded, log) = load(&layered);
            assert!(loaded.expect("loads").strategy.dry_run);
            assert_eq!(log, "", "{env}");
        }
    }

    /// A misspelt loss limit loads, keeps the base value, and is named with
    /// every other unknown key on one coded line.
    #[test]
    fn test_load_checked_names_a_misspelt_risk_key() {
        let layered = layered_config_figment("prod").merge(Toml::string(
            "[risk]\nmax_daily_loss_percnt = 1.0\n\
             [old_section]\na = 1\nb = 2\n\
             [[trading.nse_holidays]]\ndate = \"2026-01-26\"\nname = \"x\"\nnote = \"y\"\n",
        ));
        let before: ApplicationConfig = layered_config_figment("prod").extract().expect("loads");
        let (loaded, log) = load(&layered);
        let config = loaded.expect("an unknown key never stops the start");
        assert_eq!(
            config.risk.max_daily_loss_percent,
            before.risk.max_daily_loss_percent
        );
        assert_eq!(log.lines().count(), 1, "{log}");
        assert!(log.contains("ERROR"), "{log}");
        assert!(log.contains("OMS-GAP-06"), "{log}");
        assert!(log.contains("config_unknown_keys"), "{log}");
        assert!(log.contains("count=3"), "{log}");
        assert!(
            log.contains("old_section, risk.max_daily_loss_percnt, trading.nse_holidays[0].note"),
            "{log}"
        );
    }

    /// Settings that do not load are still an error, and nothing is logged.
    #[test]
    fn test_load_checked_still_refuses_a_wrong_type() {
        let layered = layered_config_figment("prod")
            .merge(Toml::string("[risk]\nmax_position_size_lots = \"many\"\n"));
        let (loaded, log) = load(&layered);
        assert!(loaded.is_err());
        assert_eq!(log, "");
    }

    /// Options, nested lists, enums and free maps are walked like the real
    /// load walks them.
    #[test]
    fn test_unknown_keys_follows_the_structs_and_not_a_list() {
        use serde::Deserialize;

        #[derive(Deserialize)]
        #[serde(rename_all = "snake_case")]
        #[allow(dead_code)] // APPROVED: test; only the walk over the fields matters
        enum Mode {
            Plain,
            Tuned { level: u8 },
        }
        #[derive(Deserialize)]
        #[allow(dead_code)] // APPROVED: test; only the walk over the fields matters
        struct Part {
            #[serde(alias = "old_rate")]
            rate: Option<f64>,
            modes: Vec<Mode>,
            free: std::collections::BTreeMap<String, i64>,
        }
        #[derive(Deserialize)]
        #[allow(dead_code)] // APPROVED: test; only the walk over the fields matters
        struct Whole {
            part: Option<Part>,
        }
        let read = |body: &str| unknown_keys::<Whole>(&Figment::from(Toml::string(body)));
        let good = "[part]\nold_rate = 2\nmodes = [\"plain\", { tuned = { level = 3 } }]\n\
                    [part.free]\nanything = 1\n";
        assert_eq!(read(good), Ok(Vec::new()));
        assert_eq!(read(""), Ok(Vec::new()));
        let bad = "[part]\nrte = 2\nmodes = [{ tuned = { level = 3, lvl = 4 } }]\n[part.free]\n";
        assert_eq!(
            read(bad),
            Ok(vec![
                "part.modes[0].tuned.lvl".to_string(),
                "part.rte".to_string()
            ])
        );
        assert!(read("[part]\nmodes = 5\n[part.free]\n").is_err());
    }
}
