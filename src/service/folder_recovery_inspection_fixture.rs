//! Owned temporary evidence preparation for the actual Controller inspection fixture.
use super::super::folder_upload_linux_io::{Binding, Store};
use super::*;
use centeral_sdk::{file_transfer::TransferDigest, live_folder_upload as upload_wire};
use std::{fs, os::unix::fs::MetadataExt, path::Path};

#[derive(Debug, PartialEq, Eq)]
struct EntryImage {
    directory: bool,
    device: u64,
    inode: u64,
    mode: u32,
    size: u64,
    modified: (i64, i64),
    changed: (i64, i64),
    bytes: Vec<u8>,
}

fn image(root: &Path) -> Result<BTreeMap<PathBuf, EntryImage>> {
    fn collect(root: &Path, path: &Path, result: &mut BTreeMap<PathBuf, EntryImage>) -> Result<()> {
        let metadata = fs::symlink_metadata(path).map_err(|error| error.to_string())?;
        if !metadata.is_file() && !metadata.is_dir() {
            return Err("Owned inspection fixture contains an unexpected file type".into());
        }
        result.insert(
            path.strip_prefix(root)
                .map_err(|error| error.to_string())?
                .to_owned(),
            EntryImage {
                directory: metadata.is_dir(),
                device: metadata.dev(),
                inode: metadata.ino(),
                mode: metadata.mode(),
                size: metadata.size(),
                modified: (metadata.mtime(), metadata.mtime_nsec()),
                changed: (metadata.ctime(), metadata.ctime_nsec()),
                bytes: if metadata.is_file() {
                    fs::read(path).map_err(|error| error.to_string())?
                } else {
                    Vec::new()
                },
            },
        );
        if metadata.is_dir() {
            for entry in fs::read_dir(path).map_err(|error| error.to_string())? {
                collect(
                    root,
                    &entry.map_err(|error| error.to_string())?.path(),
                    result,
                )?;
            }
        }
        Ok(())
    }
    let mut result = BTreeMap::new();
    collect(root, root, &mut result)?;
    Ok(result)
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) struct OwnedInspectionImage(BTreeMap<PathBuf, EntryImage>);

impl CenteralService {
    pub(crate) fn owned_inspection_image(root: &Path) -> Result<OwnedInspectionImage> {
        image(root).map(OwnedInspectionImage)
    }

    // Creates fixture-owned historical records. This is not a resumed export,
    // reconstructed old approval or a production recovery mutation operation.
    pub(crate) async fn prepare_owned_inspection_stage(
        &self,
        resource: &ResourceRecord,
        selected: &Path,
    ) -> Result<(centeral_sdk::live_folder_policy::FolderPolicyScope, String)> {
        let (account, device) = {
            let state = self.state.lock().await;
            (
                state.local_public_key.clone(),
                state.current_device_id.clone(),
            )
        };
        let stop = AtomicBool::new(false);
        let root = io::Root::open(selected, &stop)?;
        let root_binding = root
            .summary()
            .policy_identity
            .ok_or("Owned root identity unavailable")?;
        let mut store = Store::prepare(root.upload_root(&stop)?)?;
        store.initialize()?;
        let binding = Binding {
            profile: upload_wire::UploadProfile::LegacyV1,
            provider: "historical-provider".into(),
            account: account.clone(),
            device: device.clone(),
            app: resource.key.app_id.clone(),
            resource: resource.key.resource_id.clone(),
            public_key: resource.public_key.clone(),
            export: "historical-export".into(),
            revision: 2,
            root_identity: root_binding.clone(),
            session: "historical-session".into(),
            peer_account: "c".repeat(64),
            peer_device: "d".repeat(64),
        };
        let bytes = b"retained partial bytes";
        let mut digest = TransferDigest::default();
        digest.update(bytes).map_err(|error| error.to_string())?;
        let intent = upload_wire::Intent {
            parent: "root".into(),
            name: "uncommitted.bin".into(),
            size: bytes.len() as u64,
            sha256: digest.sha256(),
        };
        store.begin(binding.clone(), 1, intent, root.upload_root(&stop)?)?;
        store.chunk(&binding, 1, 0, &bytes[..5], &root.upload_root(&stop)?)?;
        let locator = store.staging_name().to_owned();
        drop(store);
        drop(root);
        let scope = centeral_sdk::live_folder_policy::FolderPolicyScope {
            target: centeral_sdk::live_folder_policy::FolderPolicyTarget {
                provider_instance: binding.provider,
                export_id: binding.export,
                export_revision: binding.revision,
            },
            account,
            device,
            resource: resource.key.clone(),
            public_key: resource.public_key.clone(),
            root_binding,
        };
        scope.validate().map_err(|error| error.to_string())?;
        Ok((scope, locator))
    }
}
