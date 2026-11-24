#![forbid(unsafe_code)]

use crate::backend::{CaptureKind, CaptureSource};
use crate::mac_capture::{CaptureBinding, MacSource, SourceIdentity, list_sources, refresh_source};
use crate::types::ProviderContext;
use std::collections::BTreeMap;
use std::sync::atomic::{AtomicU64, Ordering};

static NEXT_CHOICE: AtomicU64 = AtomicU64::new(1);

/// Owned by the local native backend. UI choices are one-use references to the
/// actual catalogue; they never encode a native window/display handle.
#[derive(Default)]
pub struct MacSourceCatalog {
    binding: Option<CaptureBinding>,
    choices: BTreeMap<String, MacSource>,
}

impl MacSourceCatalog {
    /// Run on the owned native worker because the OS catalogue waits for TCC.
    pub fn list(&mut self, provider: &ProviderContext) -> Result<Vec<CaptureSource>, String> {
        let binding = CaptureBinding {
            account_id: provider.account_id.clone(),
            generation: provider.generation,
            endpoint: provider.endpoint.clone(),
        };
        let sources = list_sources(&binding)?;
        self.publish_sources(binding, sources, &NEXT_CHOICE)
    }

    fn publish_sources(
        &mut self,
        binding: CaptureBinding,
        sources: Vec<MacSource>,
        next_choice: &AtomicU64,
    ) -> Result<Vec<CaptureSource>, String> {
        let mut rows = Vec::with_capacity(sources.len());
        let mut choices = BTreeMap::new();
        for source in sources {
            let serial = next_choice
                .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |value| {
                    value.checked_add(1)
                })
                .map_err(|_| "The local source catalogue exhausted its choice IDs")?;
            let id = format!("mac-{serial}");
            let kind = match source.identity() {
                SourceIdentity::Display { .. } => CaptureKind::Display,
                SourceIdentity::Window { .. } => CaptureKind::Window,
            };
            rows.push(CaptureSource {
                id: id.clone(),
                label: source.label().to_owned(),
                can_control: matches!(&kind, CaptureKind::Display),
                kind,
            });
            choices.insert(id, source);
        }
        // A failed catalogue refresh never leaves a partial, ownerless choice map.
        *self = Self {
            binding: Some(binding),
            choices,
        };
        Ok(rows)
    }

    /// Removal happens before the native refresh, so a failed/stale selection
    /// cannot be replayed. A new local chooser is required after failure.
    pub fn consume(&mut self, provider: &ProviderContext, id: &str) -> Result<MacSource, String> {
        let expected = CaptureBinding {
            account_id: provider.account_id.clone(),
            generation: provider.generation,
            endpoint: provider.endpoint.clone(),
        };
        if self.binding.as_ref() != Some(&expected) {
            return Err("The macOS source catalogue belongs to an earlier account lifetime".into());
        }
        let selected = self
            .choices
            .remove(id)
            .ok_or("Choose a currently listed macOS display or window")?;
        let refreshed = refresh_source(&selected)?;
        if refreshed.binding() != &expected || refreshed.rect() != selected.rect() {
            return Err("The selected macOS source changed; open the chooser again".into());
        }
        Ok(refreshed)
    }

    /// Drop this owner's local choices without consulting the OS or another session.
    pub fn retire_context(&mut self, provider: &ProviderContext) {
        let expected = CaptureBinding {
            account_id: provider.account_id.clone(),
            generation: provider.generation,
            endpoint: provider.endpoint.clone(),
        };
        match self.binding.as_ref() {
            Some(owner) if owner != &expected => {
                // Preserve a newer catalogue, but discard any inconsistent entries.
                self.choices.retain(|_, source| source.binding() == owner);
            }
            _ => self.clear(),
        }
    }

    pub fn clear(&mut self) {
        self.binding = None;
        self.choices.clear();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn provider(generation: u64, port: u16, token: &str) -> ProviderContext {
        ProviderContext {
            account_id: "test-account".into(),
            generation,
            endpoint: centeral_sdk::Endpoint {
                port,
                token: token.into(),
            },
        }
    }

    fn binding(provider: &ProviderContext) -> CaptureBinding {
        CaptureBinding {
            account_id: provider.account_id.clone(),
            generation: provider.generation,
            endpoint: provider.endpoint.clone(),
        }
    }

    fn catalogue(provider: &ProviderContext) -> MacSourceCatalog {
        let owner = binding(provider);
        MacSourceCatalog {
            binding: Some(owner.clone()),
            choices: BTreeMap::from([("current-choice".into(), MacSource::test_display(owner, 1))]),
        }
    }

    #[test]
    fn matching_retirement_removes_owner_and_choices_idempotently() {
        let provider = provider(1, 32100, "synthetic-first");
        let mut catalogue = catalogue(&provider);
        catalogue.retire_context(&provider);
        catalogue.retire_context(&provider);
        assert!(catalogue.binding.is_none());
        assert!(catalogue.choices.is_empty());
    }

    #[test]
    fn stale_retirement_preserves_new_owner_and_its_choices() {
        let current = provider(2, 32100, "synthetic-current");
        let mut catalogue = catalogue(&current);
        for stale in [
            provider(1, 32100, "synthetic-current"),
            provider(2, 32101, "synthetic-current"),
            provider(2, 32100, "synthetic-previous"),
        ] {
            catalogue.retire_context(&stale);
            assert_eq!(catalogue.binding.as_ref(), Some(&binding(&current)));
            assert_eq!(catalogue.choices.len(), 1);
            assert_eq!(
                catalogue.choices["current-choice"].binding(),
                &binding(&current)
            );
        }
    }

    #[test]
    fn ownerless_partial_catalogue_is_fully_retired() {
        let old = provider(1, 32100, "synthetic-old");
        let other = provider(2, 32101, "synthetic-other");
        let mut catalogue = catalogue(&old);
        catalogue.binding = None;
        catalogue.choices.insert(
            "uncertain-choice".into(),
            MacSource::test_display(binding(&other), 2),
        );
        catalogue.retire_context(&old);
        assert!(catalogue.binding.is_none());
        assert!(catalogue.choices.is_empty());
    }

    #[test]
    fn stale_retirement_discards_partial_old_entries_but_keeps_current_choices() {
        let old = provider(1, 32100, "synthetic-old");
        let current = provider(2, 32101, "synthetic-current");
        let mut catalogue = catalogue(&current);
        catalogue.choices.insert(
            "partial-old-choice".into(),
            MacSource::test_display(binding(&old), 2),
        );
        catalogue.retire_context(&old);
        assert_eq!(catalogue.binding.as_ref(), Some(&binding(&current)));
        assert_eq!(catalogue.choices.len(), 1);
        assert!(catalogue.choices.contains_key("current-choice"));
    }

    #[test]
    fn mismatched_consume_does_not_remove_new_owner_choices() {
        let old = provider(1, 32100, "synthetic-old");
        let current = provider(2, 32101, "synthetic-current");
        let mut catalogue = catalogue(&current);
        assert!(catalogue.consume(&old, "current-choice").is_err());
        assert_eq!(catalogue.binding.as_ref(), Some(&binding(&current)));
        assert!(catalogue.choices.contains_key("current-choice"));
    }

    #[test]
    fn failed_id_allocation_never_publishes_partial_new_catalogue() {
        let old = provider(1, 32100, "synthetic-old");
        let current = provider(2, 32101, "synthetic-current");
        let mut catalogue = catalogue(&old);
        let current_binding = binding(&current);
        let next_choice = AtomicU64::new(u64::MAX - 1);
        assert!(
            catalogue
                .publish_sources(
                    current_binding.clone(),
                    vec![
                        MacSource::test_display(current_binding.clone(), 1),
                        MacSource::test_display(current_binding, 2),
                    ],
                    &next_choice,
                )
                .is_err()
        );
        assert_eq!(catalogue.binding.as_ref(), Some(&binding(&old)));
        assert_eq!(catalogue.choices.len(), 1);
        assert_eq!(
            catalogue.choices["current-choice"].binding(),
            &binding(&old)
        );
    }

    #[test]
    fn completed_catalogue_replaces_owner_and_choices_together() {
        let old = provider(1, 32100, "synthetic-old");
        let current = provider(2, 32101, "synthetic-current");
        let mut catalogue = catalogue(&old);
        let current_binding = binding(&current);
        let next_choice = AtomicU64::new(7);
        let rows = catalogue
            .publish_sources(
                current_binding.clone(),
                vec![MacSource::test_display(current_binding.clone(), 2)],
                &next_choice,
            )
            .unwrap();
        assert_eq!(catalogue.binding.as_ref(), Some(&current_binding));
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].id, "mac-7");
        assert!(rows[0].can_control);
        assert_eq!(catalogue.choices.len(), 1);
        assert!(!catalogue.choices.contains_key("current-choice"));
        assert_eq!(catalogue.choices["mac-7"].binding(), &current_binding);
    }
}
