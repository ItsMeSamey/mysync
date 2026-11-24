#![forbid(unsafe_code)]

//! Local, one-use source selection for the Windows share dialog.

use crate::backend::{CaptureKind, CaptureSource};
use crate::types::ProviderContext;
use crate::windows_capture::{CaptureBinding, SourceChoice, SourceKind, sources};
use std::collections::BTreeMap;
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};

static NEXT_CATALOGUE: AtomicU64 = AtomicU64::new(1);

struct Catalogue {
    owner: ProviderContext,
    choices: BTreeMap<String, SourceChoice>,
}

#[derive(Default)]
pub struct WindowsSourceCatalog {
    current: Mutex<Option<Catalogue>>,
}

impl WindowsSourceCatalog {
    /// Called for the visible local share dialog, never from remote signaling.
    pub fn refresh(&self, owner: &ProviderContext) -> Result<Vec<CaptureSource>, String> {
        if owner.account_id.is_empty() {
            return Err("Sharing requires a current account".into());
        }
        let mut current = self
            .current
            .lock()
            .map_err(|_| "Desktop source list is unavailable")?;
        *current = None;
        let revision = NEXT_CATALOGUE
            .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |value| {
                value.checked_add(1)
            })
            .map_err(|_| "Desktop source selection generation exhausted")?;
        let available = sources()?;
        let mut choices = BTreeMap::new();
        let mut rows = Vec::with_capacity(available.len());
        for (index, choice) in available.into_iter().enumerate() {
            let id = format!("windows-{revision}-{index}");
            rows.push(CaptureSource {
                id: id.clone(),
                label: choice.label.clone(),
                can_control: choice.primary_display_control,
                kind: match choice.kind {
                    SourceKind::Display => CaptureKind::Display,
                    SourceKind::Window => CaptureKind::Window,
                },
            });
            choices.insert(id, choice);
        }
        *current = Some(Catalogue {
            owner: owner.clone(),
            choices,
        });
        Ok(rows)
    }

    /// Consume an exact local selection, then check the OS source still exists.
    /// An old UI completion cannot consume another provider lifetime's choices.
    pub fn consume(
        &self,
        owner: &ProviderContext,
        source_id: &str,
    ) -> Result<(CaptureBinding, SourceChoice), String> {
        let mut current = self
            .current
            .lock()
            .map_err(|_| "Desktop source list is unavailable")?;
        let catalogue = current
            .as_ref()
            .ok_or("Choose a desktop source before sharing")?;
        if !same_owner(&catalogue.owner, owner) {
            return Err("Desktop source selection belongs to another account lifetime".into());
        }
        let choice = catalogue
            .choices
            .get(source_id)
            .ok_or("Desktop source selection expired; choose a source again")?
            .clone();
        *current = None;
        drop(current);
        if !sources()?.contains(&choice) {
            return Err("The selected desktop source changed; choose it again".into());
        }
        Ok((
            CaptureBinding {
                account_id: owner.account_id.clone(),
                generation: owner.generation,
            },
            choice,
        ))
    }

    pub fn clear(&self) -> Result<(), String> {
        *self
            .current
            .lock()
            .map_err(|_| "Desktop source list is unavailable")? = None;
        Ok(())
    }

    /// Discard only this retiring provider's local source choices and credentials.
    /// No source enumeration or other native work occurs during retirement.
    pub fn retire_context(&self, owner: &ProviderContext) {
        let mut current = match self.current.lock() {
            Ok(current) => current,
            Err(poisoned) => poisoned.into_inner(),
        };
        if current
            .as_ref()
            .is_some_and(|catalogue| same_owner(&catalogue.owner, owner))
        {
            *current = None;
        }
        // Catalogue mutations replace complete values, never partially mutate an
        // owner. A surviving different owner remains valid after poison recovery.
        self.current.clear_poison();
    }
}

fn same_owner(left: &ProviderContext, right: &ProviderContext) -> bool {
    left.account_id == right.account_id
        && left.generation == right.generation
        && left.endpoint.port == right.endpoint.port
        && left.endpoint.token == right.endpoint.token
}

#[cfg(test)]
mod tests {
    use super::*;

    fn owner() -> ProviderContext {
        ProviderContext {
            account_id: "fixture-account".into(),
            generation: 7,
            endpoint: centeral_sdk::Endpoint {
                port: 12345,
                token: "fixture-token".into(),
            },
        }
    }

    fn catalogue(owner: ProviderContext) -> WindowsSourceCatalog {
        WindowsSourceCatalog {
            current: Mutex::new(Some(Catalogue {
                owner,
                choices: BTreeMap::new(),
            })),
        }
    }

    #[test]
    fn retirement_discards_matching_credentials_and_is_idempotent() {
        let owner = owner();
        let catalog = catalogue(owner.clone());
        catalog.retire_context(&owner);
        catalog.retire_context(&owner);
        assert!(catalog.current.lock().unwrap().is_none());
    }

    #[test]
    fn delayed_retirement_preserves_different_owner_lifetimes() {
        let owner = owner();
        let catalog = catalogue(owner.clone());
        let mut stale = owner.clone();
        stale.generation -= 1;
        catalog.retire_context(&stale);
        stale = owner.clone();
        stale.account_id = "other-account".into();
        catalog.retire_context(&stale);
        stale = owner.clone();
        stale.endpoint.port += 1;
        catalog.retire_context(&stale);
        stale = owner.clone();
        stale.endpoint.token = "old-fixture-token".into();
        catalog.retire_context(&stale);
        assert!(same_owner(
            &catalog.current.lock().unwrap().as_ref().unwrap().owner,
            &owner
        ));
    }

    #[test]
    fn retirement_removes_matching_credentials_after_mutex_poison() {
        let owner = owner();
        let catalog = catalogue(owner.clone());
        let poisoned = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _guard = catalog.current.lock().unwrap();
            panic!("synthetic source-list failure");
        }));
        assert!(poisoned.is_err());
        assert!(catalog.current.is_poisoned());
        catalog.retire_context(&owner);
        assert!(catalog.current.lock().unwrap().is_none());
        assert!(!catalog.current.is_poisoned());
    }
}
