//! `settings set key=value`: one tenant setting, or `key=default` to clear its override.

use std::str::FromStr;

use mindmount_proto::api::TenantSettings;

/// The value that clears an override, so the server default applies again.
pub const DEFAULT_VALUE: &str = "default";

/// The tenant settings a client can set. The names are the JSON keys of `TenantSettings`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SettingKey {
    InlineMaxBytes,
}

impl SettingKey {
    pub const ALL: [Self; 1] = [Self::InlineMaxBytes];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::InlineMaxBytes => "inline_max_bytes",
        }
    }

    pub fn from_name(name: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|key| key.as_str() == name)
    }

    /// The override's value, or `None` when the server default applies.
    pub fn read(self, settings: &TenantSettings) -> Option<String> {
        match self {
            Self::InlineMaxBytes => settings.inline_max_bytes.map(|v| v.to_string()),
        }
    }
}

/// One `key=value` of `settings set`, parsed before any request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SettingAssignment {
    InlineMaxBytes(Option<usize>),
}

impl SettingAssignment {
    pub fn apply(&self, settings: &mut TenantSettings) {
        match *self {
            Self::InlineMaxBytes(value) => settings.inline_max_bytes = value,
        }
    }
}

fn value<T: FromStr>(key: &str, raw: &str) -> Result<Option<T>, String> {
    if raw == DEFAULT_VALUE {
        return Ok(None);
    }
    raw.parse().map(Some).map_err(|_| {
        format!("{key}: expected a non-negative number or {DEFAULT_VALUE}, got {raw:?}")
    })
}

impl FromStr for SettingAssignment {
    type Err = String;

    fn from_str(raw: &str) -> Result<Self, Self::Err> {
        let (key, raw_value) = raw
            .split_once('=')
            .ok_or_else(|| format!("expected key=value, got {raw:?}"))?;
        let setting = SettingKey::from_name(key).ok_or_else(|| {
            let known = SettingKey::ALL.map(SettingKey::as_str).join(", ");
            format!("unknown setting {key:?}; known: {known}")
        })?;
        match setting {
            SettingKey::InlineMaxBytes => Ok(Self::InlineMaxBytes(value(key, raw_value)?)),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_set_changes_its_key() {
        let mut settings = TenantSettings::default();
        "inline_max_bytes=10"
            .parse::<SettingAssignment>()
            .unwrap()
            .apply(&mut settings);
        assert_eq!(settings.inline_max_bytes, Some(10));
    }

    #[test]
    fn default_clears_an_override() {
        let mut settings = TenantSettings {
            inline_max_bytes: Some(1024),
        };
        "inline_max_bytes=default"
            .parse::<SettingAssignment>()
            .unwrap()
            .apply(&mut settings);
        assert_eq!(settings.inline_max_bytes, None);
    }

    #[test]
    fn unknown_keys_and_bad_values_are_rejected() {
        let cases = [
            (
                "inline_max=1",
                "unknown setting \"inline_max\"; known: inline_max_bytes",
            ),
            (
                "inline_max_bytes=-1",
                "inline_max_bytes: expected a non-negative number or default, got \"-1\"",
            ),
            (
                "inline_max_bytes",
                "expected key=value, got \"inline_max_bytes\"",
            ),
            (
                "inline_max_bytes=lots",
                "inline_max_bytes: expected a non-negative number or default, got \"lots\"",
            ),
        ];
        for (raw, reason) in cases {
            assert_eq!(
                raw.parse::<SettingAssignment>(),
                Err(reason.to_owned()),
                "{raw}"
            );
        }
    }
}
