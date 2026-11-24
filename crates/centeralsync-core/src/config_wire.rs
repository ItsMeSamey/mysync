//! Private attachment-store format. Shared manifests/resources are unchanged.
use super::{Config, SyncMode, SyncSet};
use serde::de::Error as _;
use serde::ser::{Error as _, SerializeStruct};
use serde::{Deserialize, Deserializer, Serialize, Serializer};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct VersionedSets {
    version: u8,
    #[serde(default, deserialize_with = "present_app_id")]
    app_id: Option<String>,
    items: Vec<SyncSet>,
}
fn present_app_id<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Option<String>, D::Error> {
    let id = String::deserialize(deserializer)?;
    if !centeral_sdk::protocol::validate_app_id(&id) {
        return Err(D::Error::custom("invalid application identity"));
    }
    Ok(Some(id))
}

#[derive(Deserialize)]
#[serde(untagged)]
enum SetsWire {
    Legacy(Vec<SyncSet>),
    Versioned(VersionedSets),
}
impl Default for SetsWire {
    fn default() -> Self {
        Self::Legacy(Vec::new())
    }
}
#[derive(Deserialize)]
struct ConfigWire {
    device_id: String,
    #[serde(default)]
    sets: SetsWire,
}
#[derive(Serialize)]
struct VersionedSetsRef<'a> {
    version: u8,
    #[serde(skip_serializing_if = "Option::is_none")]
    app_id: Option<&'a str>,
    items: &'a [SyncSet],
}
impl<'de> Deserialize<'de> for Config {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let wire = ConfigWire::deserialize(deserializer)?;
        let (sets, sets_version, app_id) = match wire.sets {
            SetsWire::Legacy(sets) => {
                if sets.iter().any(|set| set.mode != SyncMode::SendReceive) {
                    return Err(D::Error::custom(
                        "directional modes require the versioned attachment store",
                    ));
                }
                (sets, 1, None)
            }
            SetsWire::Versioned(value) if value.version == 2 => (value.items, 2, value.app_id),
            SetsWire::Versioned(_) => {
                return Err(D::Error::custom("unsupported attachment-store version"));
            }
        };
        Ok(Self {
            device_id: wire.device_id,
            sets,
            sets_version,
            app_id,
        })
    }
}
impl Serialize for Config {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut state = serializer.serialize_struct("Config", 2)?;
        state.serialize_field("device_id", &self.device_id)?;
        match self.sets_version {
            1 if self.app_id.is_none()
                && self
                    .sets
                    .iter()
                    .all(|set| set.mode == SyncMode::SendReceive) =>
            {
                state.serialize_field("sets", &self.sets)?;
            }
            2 => state.serialize_field(
                "sets",
                &VersionedSetsRef {
                    version: 2,
                    app_id: self.app_id.as_deref(),
                    items: &self.sets,
                },
            )?,
            _ => {
                return Err(S::Error::custom(
                    "invalid attachment-store version for selected modes",
                ));
            }
        }
        state.end()
    }
}
