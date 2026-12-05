// SPDX-License-Identifier: GPL-3.0-only
//! Decode only the saved Android folder projection from "sync"/"sets".
//! No preference, filesystem, grant or provider access belongs in this module.

use centeralsync_mode::SyncMode;
use serde_json::{Map, Value};
use std::{collections::HashSet, error::Error, fmt};

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AndroidSavedFolder {
    pub id: String,
    pub name: String,
    /// A literal Android URI, not a filesystem path.
    pub tree_uri: String,
    pub account_id: Option<String>,
    pub group_ids: Vec<String>,
    pub last_sync_ms: i64,
    pub last_conflict_count: i32,
    pub last_conflict_ms: i64,
    pub mode: SyncMode,
    pub resource_creation_pending: bool,
    pub enabled: bool,
}

#[derive(Debug, PartialEq, Eq)]
pub enum CatalogError {
    Json { line: usize, column: usize },
    ExpectedArray,
    Row { index: usize, reason: RowError },
}

#[derive(Debug, PartialEq, Eq)]
pub enum RowError {
    ExpectedObject,
    MissingField(&'static str),
    InvalidId,
    InvalidAccountId,
    InvalidGroups,
    InvalidGroup { index: usize },
    InvalidMode,
    UnknownMode,
    InvalidCreationIntent,
    InvalidEnabled,
}

impl fmt::Display for CatalogError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Json { line, column } => {
                write!(
                    f,
                    "Invalid saved sync folders (line {line}, column {column})"
                )
            }
            Self::ExpectedArray => {
                f.write_str("Invalid saved sync folders: expected a folder list")
            }
            Self::Row { index, reason } => write!(f, "Saved sync folder {}: {reason}", index + 1),
        }
    }
}

impl Error for CatalogError {}

impl fmt::Display for RowError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::ExpectedObject => f.write_str("Expected a saved folder object"),
            Self::MissingField(field) => write!(f, "Missing saved folder field {field}"),
            Self::InvalidId => f.write_str("Invalid saved sync folder identity"),
            Self::InvalidAccountId => f.write_str("Invalid saved sync folder account identity"),
            Self::InvalidGroups => f.write_str("Invalid saved group_ids: expected an array"),
            Self::InvalidGroup { index } => {
                write!(f, "Invalid saved group_ids[{index}]: expected a string")
            }
            Self::InvalidMode => f.write_str("Invalid saved sync mode"),
            Self::UnknownMode => {
                f.write_str("Unknown saved sync mode; the folder has been kept unchanged")
            }
            Self::InvalidCreationIntent => f.write_str("Invalid saved sync creation intent"),
            Self::InvalidEnabled => f.write_str("Invalid saved automatic sync preference"),
        }
    }
}

/// None is a missing preference, not a request to initialize a catalog.
/// Some([]) is a present empty catalog. An error rejects the entire attempted
/// snapshot; the caller can keep displaying any previously accepted rows.
pub fn decode_saved_catalog(
    sets: Option<&str>,
) -> Result<Option<Vec<AndroidSavedFolder>>, CatalogError> {
    let Some(sets) = sets else { return Ok(None) };
    let Value::Array(values) =
        serde_json::from_str::<Value>(sets).map_err(|error| CatalogError::Json {
            line: error.line(),
            column: error.column(),
        })?
    else {
        return Err(CatalogError::ExpectedArray);
    };
    let mut rows = Vec::with_capacity(values.len());
    for (index, value) in values.into_iter().enumerate() {
        rows.push(decode_row(value).map_err(|reason| CatalogError::Row { index, reason })?);
    }
    Ok(Some(rows))
}

fn decode_row(value: Value) -> Result<AndroidSavedFolder, RowError> {
    let Value::Object(mut row) = value else {
        return Err(RowError::ExpectedObject);
    };
    let id = required_text(&mut row, "id")?;
    if id.len() != 32
        || !id
            .bytes()
            .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
    {
        return Err(RowError::InvalidId);
    }
    let name = required_text(&mut row, "name")?;
    let tree_uri = required_text(&mut row, "tree_uri")?;
    let group_ids = group_ids(row.remove("group_ids"))?;
    let account_id = row.remove("account_id").map(account_id).transpose()?;
    let (last_sync_ms, last_conflict_count, last_conflict_ms) = (
        opt_long(row.get("last_sync_ms")),
        opt_int(row.get("last_conflict_count")),
        opt_long(row.get("last_conflict_ms")),
    );
    let mode = match row.get("mode") {
        None => SyncMode::SendReceive,
        Some(Value::String(wire)) => match wire.as_str() {
            "send_receive" => SyncMode::SendReceive,
            "send_only" => SyncMode::SendOnly,
            "receive_only" => SyncMode::ReceiveOnly,
            _ => return Err(RowError::UnknownMode),
        },
        _ => return Err(RowError::InvalidMode),
    };
    let resource_creation_pending = optional_bool(
        row.get("resource_creation_pending"),
        false,
        RowError::InvalidCreationIntent,
    )?;
    let enabled = optional_bool(row.get("enabled"), true, RowError::InvalidEnabled)?;
    Ok(AndroidSavedFolder {
        id,
        name,
        tree_uri,
        account_id,
        group_ids,
        last_sync_ms,
        last_conflict_count,
        last_conflict_ms,
        mode,
        resource_creation_pending,
        enabled,
    })
}

fn required_text(row: &mut Map<String, Value>, key: &'static str) -> Result<String, RowError> {
    match row.remove(key) {
        // Return stored strings literally. Android JSONObject.getString also
        // stringifies other present JSON values; the group/mode fields do not.
        Some(Value::String(value)) => Ok(value),
        Some(value) => Ok(value.to_string()),
        None => Err(RowError::MissingField(key)),
    }
}

fn account_id(value: Value) -> Result<String, RowError> {
    let Value::String(mut value) = value else {
        return Err(RowError::InvalidAccountId);
    };
    if value.len() != 64 || !value.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(RowError::InvalidAccountId);
    }
    // The existing decoder canonicalizes only this saved display value.
    // This is not an assertion about the current account.
    value.make_ascii_lowercase();
    Ok(value)
}

fn group_ids(value: Option<Value>) -> Result<Vec<String>, RowError> {
    let Some(value) = value else {
        return Ok(Vec::new());
    };
    let Value::Array(values) = value else {
        return Err(RowError::InvalidGroups);
    };
    // Match Kotlin's ordered set without cloning the owned group strings.
    let mut duplicates = Vec::new();
    {
        let mut seen = HashSet::new();
        for (index, value) in values.iter().enumerate() {
            let group = value.as_str().ok_or(RowError::InvalidGroup { index })?;
            if values.len() > 1 && !seen.insert(group) {
                duplicates.push(index);
            }
        }
    }
    let mut groups = Vec::with_capacity(values.len() - duplicates.len());
    let mut duplicates = duplicates.into_iter().peekable();
    for (index, value) in values.into_iter().enumerate() {
        if duplicates.next_if_eq(&index).is_none()
            && let Value::String(group) = value
        {
            groups.push(group);
        }
    }
    Ok(groups)
}

fn optional_bool(value: Option<&Value>, default: bool, error: RowError) -> Result<bool, RowError> {
    match value {
        None => Ok(default),
        Some(Value::Bool(value)) => Ok(*value),
        _ => Err(error),
    }
}

fn number_text(value: &str) -> Option<f64> {
    // JSONObject's optional numeric accessors accept numeric strings.
    let value = value.trim_matches(|c| c <= ' ');
    match value {
        "Infinity" | "+Infinity" => return Some(f64::INFINITY),
        "-Infinity" => return Some(f64::NEG_INFINITY),
        _ => {}
    }
    let decimal = value.strip_suffix(['d', 'D', 'f', 'F']).unwrap_or(value);
    // Rust also recognizes short spellings like "inf"; Android does not.
    if !decimal
        .bytes()
        .all(|byte| matches!(byte, b'0'..=b'9' | b'.' | b'+' | b'-' | b'e' | b'E'))
    {
        return None;
    }
    decimal.parse().ok()
}

fn opt_long(value: Option<&Value>) -> i64 {
    match value {
        Some(Value::Number(number)) => number
            .as_i64()
            .or_else(|| number.as_f64().map(|value| value as i64)),
        Some(Value::String(raw)) => number_text(raw).map(|value| value as i64),
        _ => None,
    }
    .unwrap_or(0)
}

fn opt_int(value: Option<&Value>) -> i32 {
    match value {
        Some(Value::Number(number)) => number
            .as_i64()
            .map(|value| value as i32)
            .or_else(|| number.as_f64().map(|value| value as i32)),
        Some(Value::String(raw)) => number_text(raw).map(|value| value as i32),
        _ => None,
    }
    .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const A: &str = "01010101010101010101010101010101";
    const B: &str = "02020202020202020202020202020202";
    const URI: &str = "content://fixture.documents/tree/primary%3ASync%2fstudy%2520";

    fn legacy(id: &str) -> Value {
        json!({"id": id, "name": "  Archive \u{1f4c1}  ", "tree_uri": URI})
    }

    fn decode(values: Value) -> Result<Vec<AndroidSavedFolder>, CatalogError> {
        decode_saved_catalog(Some(&values.to_string())).map(Option::unwrap)
    }

    #[test]
    fn missing_empty_and_malformed_are_distinct() {
        assert_eq!(decode_saved_catalog(None), Ok(None));
        assert_eq!(decode_saved_catalog(Some("[]")), Ok(Some(Vec::new())));
        assert_eq!(
            decode_saved_catalog(Some("null")),
            Err(CatalogError::ExpectedArray)
        );
        assert_eq!(
            decode_saved_catalog(Some("{}")),
            Err(CatalogError::ExpectedArray)
        );
        for raw in ["", "[", "[{}] trailing"] {
            assert!(matches!(
                decode_saved_catalog(Some(raw)),
                Err(CatalogError::Json { .. })
            ));
        }
    }

    #[test]
    fn legacy_and_current_rows_keep_order_and_literal_labels() {
        let mut current = legacy(B);
        current["name"] = json!("Current name");
        current["mode"] = json!("receive_only");
        current["last_sync_ms"] = json!(1_234_567_890_i64);
        current["last_conflict_count"] = json!(5);
        current["last_conflict_ms"] = json!("1234567891");
        current["enabled"] = json!(false);
        current["resource_creation_pending"] = json!(true);
        current["account_id"] = json!("AB".repeat(32));
        current["group_ids"] = json!(["z", "a", "z", "null"]);
        current["unknown_future_field"] = Value::Null;

        let rows = decode(json!([current, legacy(A), legacy(B)])).unwrap();
        assert_eq!(
            rows.iter().map(|row| row.id.as_str()).collect::<Vec<_>>(),
            [B, A, B]
        );
        let [current, legacy, _] = rows.as_slice() else {
            unreachable!()
        };
        assert_eq!(current.tree_uri, URI);
        assert_eq!(
            current.account_id.as_deref(),
            Some("ab".repeat(32).as_str())
        );
        assert_eq!(current.group_ids, ["z", "a", "null"]);
        assert_eq!(current.mode, SyncMode::ReceiveOnly);
        assert!(!current.enabled && current.resource_creation_pending);
        assert_eq!(
            (
                current.last_sync_ms,
                current.last_conflict_count,
                current.last_conflict_ms
            ),
            (1_234_567_890, 5, 1_234_567_891),
        );
        assert_eq!(legacy.tree_uri, URI);
        assert_eq!(legacy.name, "  Archive \u{1f4c1}  ");
        assert_eq!(legacy.account_id, None);
        assert_eq!(legacy.mode, SyncMode::SendReceive);
        assert!(legacy.enabled && !legacy.resource_creation_pending);
        assert!(legacy.group_ids.is_empty());
        assert_eq!(
            (
                legacy.last_sync_ms,
                legacy.last_conflict_count,
                legacy.last_conflict_ms
            ),
            (0, 0, 0),
        );
    }

    #[test]
    fn optional_reporting_values_follow_numeric_accessor_defaults() {
        let mut row = legacy(A);
        row["mode"] = json!("send_only");
        row["last_sync_ms"] = json!("bad");
        row["last_conflict_count"] = json!("  3.9  ");
        row["last_conflict_ms"] = Value::Null;
        let rows = decode(json!([row])).unwrap();
        assert_eq!(rows[0].mode, SyncMode::SendOnly);
        assert_eq!(
            (
                rows[0].last_sync_ms,
                rows[0].last_conflict_count,
                rows[0].last_conflict_ms
            ),
            (0, 3, 0),
        );
    }

    #[test]
    fn malformed_present_fields_never_replace_a_good_prefix() {
        for (key, value, reason) in [
            (
                "id",
                json!("ABCDEF0123456789ABCDEF0123456789"),
                RowError::InvalidId,
            ),
            ("account_id", Value::Null, RowError::InvalidAccountId),
            ("group_ids", Value::Null, RowError::InvalidGroups),
            (
                "group_ids",
                json!(["null", null]),
                RowError::InvalidGroup { index: 1 },
            ),
            (
                "group_ids",
                json!(["7", 7]),
                RowError::InvalidGroup { index: 1 },
            ),
            ("mode", Value::Null, RowError::InvalidMode),
            ("mode", json!("future_mode"), RowError::UnknownMode),
            ("enabled", json!("false"), RowError::InvalidEnabled),
            (
                "resource_creation_pending",
                json!(0),
                RowError::InvalidCreationIntent,
            ),
        ] {
            let mut bad = legacy(B);
            bad[key] = value;
            assert_eq!(
                decode(json!([legacy(A), bad])),
                Err(CatalogError::Row { index: 1, reason })
            );
        }
        let mut missing = legacy(B);
        missing.as_object_mut().unwrap().remove("tree_uri");
        assert_eq!(
            decode(json!([missing])),
            Err(CatalogError::Row {
                index: 0,
                reason: RowError::MissingField("tree_uri")
            }),
        );
        assert_eq!(
            decode(json!([legacy(A), true])),
            Err(CatalogError::Row {
                index: 1,
                reason: RowError::ExpectedObject
            }),
        );
    }
}
