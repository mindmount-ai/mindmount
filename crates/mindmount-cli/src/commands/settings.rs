//! `settings set key=value`: one tenant setting, or `key=default` to clear its override.

use std::str::FromStr;

use mindmount_proto::api::TenantSettings;

/// The value that clears an override, so the server default applies again.
pub const DEFAULT_VALUE: &str = "default";

/// The tenant settings a client can set. The names are the JSON keys of `TenantSettings`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SettingKey {
    InlineTextMaxBytes,
    SnapshotRetentionDays,
    SnapshotKeepLast,
}

impl SettingKey {
    pub const ALL: [Self; 3] = [
        Self::InlineTextMaxBytes,
        Self::SnapshotRetentionDays,
        Self::SnapshotKeepLast,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::InlineTextMaxBytes => "inline_text_max_bytes",
            Self::SnapshotRetentionDays => "snapshot_retention_days",
            Self::SnapshotKeepLast => "snapshot_keep_last",
        }
    }

    pub fn from_name(name: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|key| key.as_str() == name)
    }

    /// The override's value, or `None` when the server default applies.
    pub fn read(self, settings: &TenantSettings) -> Option<String> {
        match self {
            Self::InlineTextMaxBytes => settings.inline_text_max_bytes.map(|v| v.to_string()),
            Self::SnapshotRetentionDays => settings.snapshot_retention_days.map(|v| v.to_string()),
            Self::SnapshotKeepLast => settings.snapshot_keep_last.map(|v| v.to_string()),
        }
    }
}

/// One `key=value` of `settings set`, parsed before any request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SettingAssignment {
    InlineTextMaxBytes(Option<usize>),
    SnapshotRetentionDays(Option<u32>),
    SnapshotKeepLast(Option<u32>),
}

impl SettingAssignment {
    pub fn apply(&self, settings: &mut TenantSettings) {
        match *self {
            Self::InlineTextMaxBytes(value) => settings.inline_text_max_bytes = value,
            Self::SnapshotRetentionDays(value) => settings.snapshot_retention_days = value,
            Self::SnapshotKeepLast(value) => settings.snapshot_keep_last = value,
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
            SettingKey::InlineTextMaxBytes => Ok(Self::InlineTextMaxBytes(value(key, raw_value)?)),
            SettingKey::SnapshotRetentionDays => {
                Ok(Self::SnapshotRetentionDays(value(key, raw_value)?))
            }
            SettingKey::SnapshotKeepLast => Ok(Self::SnapshotKeepLast(value(key, raw_value)?)),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_set_changes_only_its_key() {
        let mut settings = TenantSettings {
            inline_text_max_bytes: None,
            snapshot_retention_days: Some(365),
            snapshot_keep_last: Some(50),
        };
        "snapshot_keep_last=10"
            .parse::<SettingAssignment>()
            .unwrap()
            .apply(&mut settings);
        assert_eq!(settings.snapshot_keep_last, Some(10));
        assert_eq!(settings.snapshot_retention_days, Some(365));
    }

    #[test]
    fn default_clears_an_override() {
        let mut settings = TenantSettings {
            snapshot_retention_days: Some(365),
            ..TenantSettings::default()
        };
        "snapshot_retention_days=default"
            .parse::<SettingAssignment>()
            .unwrap()
            .apply(&mut settings);
        assert_eq!(settings.snapshot_retention_days, None);
    }

    #[test]
    fn unknown_keys_and_bad_values_are_rejected() {
        let cases = [
            (
                "snapshot_keep=1",
                "unknown setting \"snapshot_keep\"; known: inline_text_max_bytes, \
                 snapshot_retention_days, snapshot_keep_last",
            ),
            (
                "snapshot_keep_last=-1",
                "snapshot_keep_last: expected a non-negative number or default, got \"-1\"",
            ),
            (
                "snapshot_keep_last",
                "expected key=value, got \"snapshot_keep_last\"",
            ),
            (
                "inline_text_max_bytes=lots",
                "inline_text_max_bytes: expected a non-negative number or default, got \"lots\"",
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
