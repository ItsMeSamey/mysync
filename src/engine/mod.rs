//! Centeral engine — entries, groups, file sharing orchestration.

pub mod entry;
pub mod group;

use std::sync::Arc;

use crate::net::Swarm;
use serde::{Deserialize, Serialize};

#[derive(Default, Serialize, Deserialize)]
struct PersistedState {
    entries: Vec<crate::core::EntryMeta>,
    groups: Vec<group::GroupInfo>,
    #[serde(default)]
    tunnels: Vec<centeral_core::tunnel::TunnelRequest>,
}

/// The central engine that ties storage, networking, and sync together.
pub struct Engine {
    base_path: std::path::PathBuf,
    pub swarm: Option<Arc<Swarm>>,
    /// All local entries keyed by their discovery-key hex.
    pub entries: Vec<entry::EntryInfo>,
    /// Groups we participate in.
    pub groups: Vec<group::GroupInfo>,
    /// Locally exposed services. Authorization is enforced by signed grants.
    pub tunnels: Vec<centeral_core::tunnel::TunnelRequest>,
}

impl Engine {
    pub fn new(base_path: std::path::PathBuf) -> Self {
        let persisted = Self::load_state(&base_path).unwrap_or_default();
        Self {
            base_path,
            swarm: None,
            entries: persisted.entries.into_iter().map(Into::into).collect(),
            groups: persisted.groups,
            tunnels: persisted.tunnels,
        }
    }

    pub fn cores_path(&self) -> std::path::PathBuf {
        self.base_path.join("cores")
    }

    pub fn add_entry(&mut self, meta: crate::core::EntryMeta) -> Result<(), String> {
        self.entries.push(meta.into());
        self.persist()
    }

    pub fn add_group(&mut self, group: group::GroupInfo) -> Result<(), String> {
        self.groups.push(group);
        self.persist()
    }

    pub fn update_latest_group(
        &mut self,
        member_key: &str,
        entry_key: &str,
        access: group::AccessMode,
    ) -> Result<String, String> {
        let group = self
            .groups
            .last_mut()
            .ok_or_else(|| "create a group before editing its policy".to_string())?;
        if !member_key.trim().is_empty() {
            group.add_member_hex(member_key)?;
        }
        if !entry_key.trim().is_empty() {
            group.share_entry_hex(entry_key, access)?;
        }
        let name = group.name.clone();
        let snapshot = serde_json::to_vec(group).map_err(|e| format!("encode policy: {e}"))?;
        let core_path = self
            .base_path
            .join("cores")
            .join(format!("group-{}", hex::encode(group.id.0)));
        append_core_block(core_path, snapshot)?;
        self.persist()?;
        Ok(name)
    }

    pub fn add_tunnel(
        &mut self,
        tunnel: centeral_core::tunnel::TunnelRequest,
    ) -> Result<(), String> {
        if self
            .tunnels
            .iter()
            .any(|existing| existing.service == tunnel.service)
        {
            return Err("a tunnel with this service name already exists".into());
        }
        self.tunnels.push(tunnel);
        self.persist()
    }

    fn state_path(base_path: &std::path::Path) -> std::path::PathBuf {
        base_path.join("registry.json")
    }

    fn load_state(base_path: &std::path::Path) -> Result<PersistedState, String> {
        let path = Self::state_path(base_path);
        if !path.exists() {
            return Ok(PersistedState::default());
        }
        let bytes = std::fs::read(path).map_err(|e| format!("read registry: {e}"))?;
        serde_json::from_slice(&bytes).map_err(|e| format!("decode registry: {e}"))
    }

    fn persist(&self) -> Result<(), String> {
        std::fs::create_dir_all(&self.base_path)
            .map_err(|e| format!("create data directory: {e}"))?;
        let state = PersistedState {
            entries: self
                .entries
                .iter()
                .map(|entry| entry.meta.clone())
                .collect(),
            groups: self.groups.clone(),
            tunnels: self.tunnels.clone(),
        };
        let bytes =
            serde_json::to_vec_pretty(&state).map_err(|e| format!("encode registry: {e}"))?;
        std::fs::write(Self::state_path(&self.base_path), bytes)
            .map_err(|e| format!("write registry: {e}"))
    }
}

fn append_core_block(path: std::path::PathBuf, block: Vec<u8>) -> Result<(), String> {
    std::thread::spawn(move || {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .map_err(|e| format!("start core worker: {e}"))?;
        runtime.block_on(async move {
            let mut core = centeral_core::log::CoreLog::create(path)
                .await
                .map_err(|e| e.to_string())?;
            core.append(&block).await.map_err(|e| e.to_string())?;
            Ok(())
        })
    })
    .join()
    .map_err(|_| "core worker panicked".to_string())?
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn registry_survives_restart() {
        let temp = tempfile::tempdir().unwrap();
        let mut engine = Engine::new(temp.path().to_path_buf());
        engine
            .add_entry(crate::core::EntryMeta {
                id: hex::encode([1; 32]),
                name: "calendar".into(),
                app: "test.calendar".into(),
                schema_version: 1,
                created_at: 1,
            })
            .unwrap();
        engine
            .add_group(group::GroupInfo::with_id(
                "family",
                crate::core::GroupId([2; 32]),
            ))
            .unwrap();

        let reopened = Engine::new(temp.path().to_path_buf());
        assert_eq!(reopened.entries.len(), 1);
        assert_eq!(reopened.groups.len(), 1);
        assert_eq!(reopened.entries[0].meta.name, "calendar");
    }

    #[test]
    fn group_policy_is_appended_to_manifest_core() {
        let temp = tempfile::tempdir().unwrap();
        let base = temp.path().to_path_buf();
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let (group, core_path) = runtime.block_on(async {
            let temporary = base.join("cores").join("group-test");
            let mut core = centeral_core::log::CoreLog::create(&temporary)
                .await
                .unwrap();
            let group = group::GroupInfo::with_id("team", crate::core::GroupId(core.key()));
            core.append(&serde_json::to_vec(&group).unwrap())
                .await
                .unwrap();
            drop(core);
            let final_path = base
                .join("cores")
                .join(format!("group-{}", hex::encode(group.id.0)));
            std::fs::rename(temporary, &final_path).unwrap();
            (group, final_path)
        });

        let mut engine = Engine::new(base);
        engine.add_group(group).unwrap();
        engine
            .update_latest_group(
                &hex::encode([3; 32]),
                &hex::encode([4; 32]),
                group::AccessMode::ReadWrite,
            )
            .unwrap();

        runtime.block_on(async {
            let mut core = centeral_core::log::CoreLog::create(core_path)
                .await
                .unwrap();
            assert_eq!(core.len(), 2);
            let snapshot: group::GroupInfo =
                serde_json::from_slice(&core.get(1).await.unwrap().unwrap()).unwrap();
            assert_eq!(snapshot.members.len(), 1);
            assert_eq!(snapshot.shares[0].access, group::AccessMode::ReadWrite);
        });
    }
}
