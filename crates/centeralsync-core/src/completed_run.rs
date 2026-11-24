//! Completed local work only. No peer identity, acknowledgement or filesystem
//! freshness is inferred from a manifest origin or the checkpoint below.
use crate::{Manifest, SyncMode, SyncReport, SyncSet};
use centeral_sdk::folder_run::{FolderRunBundle, FolderRunCompletion};
use centeral_sdk::managed_sync::ManagedSyncMode;
use centeral_sdk::protocol::ResourceRecord;
use sha2::{Digest, Sha256};

/// The existing report plus opt-in evidence of one fully finalized local run.
/// `None` means no completion observation (including a disabled/no-op executor),
/// not that all peers have completed. Existing APIs do not compute this digest.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SyncRunResult {
    pub report: SyncReport,
    pub completed: Option<FolderRunCompletion>,
}

pub(crate) fn completion(
    app_id: &str,
    set: &SyncSet,
    resources: &[ResourceRecord],
    manifest: &Manifest,
    report: &SyncReport,
) -> Option<FolderRunCompletion> {
    let bundle = FolderRunBundle::from_resources(app_id, &set.id, resources)?;
    let logical_entries = u64::try_from(manifest.entries.len()).ok()?;
    Some(FolderRunCompletion {
        checkpoint: checkpoint(&bundle, manifest),
        bundle,
        mode: match set.mode {
            SyncMode::SendReceive => ManagedSyncMode::SendReceive,
            SyncMode::SendOnly => ManagedSyncMode::SendOnly,
            SyncMode::ReceiveOnly => ManagedSyncMode::ReceiveOnly,
        },
        logical_entries,
        uploaded: u64::try_from(report.uploaded).ok()?,
        downloaded: u64::try_from(report.downloaded).ok()?,
        deleted_local: u64::try_from(report.deleted_local).ok()?,
        deleted_remote: u64::try_from(report.deleted_remote).ok()?,
        conflicts: u64::try_from(report.conflicts).ok()?,
        preserved_local: u64::try_from(report.preserved_local.len()).ok()?,
    })
}

/// Canonical versioned logical-view checkpoint. BTreeMap order is stable; all
/// variable strings are length-delimited, and absent object keys differ from
/// present-empty keys. This streams existing metadata, never file contents.
fn checkpoint(bundle: &FolderRunBundle, manifest: &Manifest) -> [u8; 32] {
    let mut hash = Sha256::new();
    hash.update(b"centeral.folder.completed-logical-view.v1\0");
    field(&mut hash, bundle.app_id());
    field(&mut hash, bundle.set_id());
    for key in bundle.public_keys() {
        field(&mut hash, key);
    }
    hash.update((manifest.entries.len() as u64).to_be_bytes());
    for (path, entry) in &manifest.entries {
        field(&mut hash, path);
        field(&mut hash, &entry.content_hash);
        hash.update(entry.size.to_be_bytes());
        hash.update(entry.modified_ms.to_be_bytes());
        hash.update([u8::from(entry.deleted)]);
        field(&mut hash, &entry.origin);
        hash.update(entry.chunks.to_be_bytes());
        match &entry.object_key {
            Some(key) => {
                hash.update([1]);
                field(&mut hash, key);
            }
            None => hash.update([0]),
        }
    }
    hash.finalize().into()
}

fn field(hash: &mut Sha256, value: &str) {
    hash.update((value.len() as u64).to_be_bytes());
    hash.update(value.as_bytes());
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ManifestEntry;
    use centeral_sdk::protocol::{ResourceKey, ResourceKind};
    use std::collections::BTreeMap;

    fn bundle(key_digit: char) -> FolderRunBundle {
        let set = "1".repeat(32);
        let records: Vec<_> = [
            ("files", ResourceKind::Hyperdrive),
            ("manifest", ResourceKind::KeyValue),
            ("entries", ResourceKind::AppendOnlyLog),
        ]
        .into_iter()
        .map(|(suffix, kind)| ResourceRecord {
            key: ResourceKey {
                app_id: "owned.sync".into(),
                resource_id: format!("sync/{set}/{suffix}"),
            },
            display_name: "Not checkpoint identity".into(),
            kind,
            public_key: key_digit.to_string().repeat(64),
            metadata: BTreeMap::from([("centeralsync.set_id".into(), set.clone())]),
        })
        .collect();
        FolderRunBundle::from_resources("owned.sync", &set, &records).unwrap()
    }

    fn entry() -> ManifestEntry {
        ManifestEntry {
            content_hash: "a".repeat(64),
            size: 2,
            modified_ms: 3,
            deleted: false,
            origin: "4".repeat(32),
            chunks: 1,
            object_key: None,
        }
    }

    #[test]
    fn checkpoint_changes_for_every_logical_field_and_bundle_identity() {
        let bundle = bundle('a');
        let manifest = Manifest {
            entries: BTreeMap::from([("owned.txt".into(), entry())]),
        };
        let original = checkpoint(&bundle, &manifest);
        let mut alternatives = Vec::new();
        for field in 0..7 {
            let mut next = manifest.clone();
            let entry = next.entries.get_mut("owned.txt").unwrap();
            match field {
                0 => entry.content_hash = "b".repeat(64),
                1 => entry.size += 1,
                2 => entry.modified_ms += 1,
                3 => entry.deleted = true,
                4 => entry.origin = "5".repeat(32),
                5 => entry.chunks += 1,
                6 => entry.object_key = Some(String::new()),
                _ => unreachable!(),
            }
            alternatives.push(next);
        }
        let mut renamed = manifest.clone();
        let value = renamed.entries.remove("owned.txt").unwrap();
        renamed.entries.insert("renamed.txt".into(), value);
        alternatives.push(renamed);
        for next in alternatives {
            assert_ne!(original, checkpoint(&bundle, &next));
        }
        assert_ne!(original, checkpoint(&self::bundle('b'), &manifest));
        assert_ne!(original, checkpoint(&bundle, &Manifest::default()));
    }

    #[test]
    fn checkpoint_ignores_map_insertion_order_but_not_field_boundaries() {
        let bundle = bundle('a');
        let mut first = Manifest::default();
        first.entries.insert("a".into(), entry());
        first.entries.insert("b".into(), entry());
        let mut second = Manifest::default();
        second.entries.insert("b".into(), entry());
        second.entries.insert("a".into(), entry());
        assert_eq!(checkpoint(&bundle, &first), checkpoint(&bundle, &second));
        let mut left = Sha256::new();
        field(&mut left, "ab");
        field(&mut left, "c");
        let mut right = Sha256::new();
        field(&mut right, "a");
        field(&mut right, "bc");
        assert_ne!(left.finalize(), right.finalize());
    }
}
