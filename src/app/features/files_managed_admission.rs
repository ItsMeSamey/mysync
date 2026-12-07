//! Native/managed coordination inside the one main-app folder owner.
//! This is not an exclusive lease over unrelated standalone/private consumers.
use super::*;
use centeralsync_core::{RootProof, RootSnapshot};

#[derive(Clone, Debug)]
pub(super) struct Admission {
    context: Option<Context>,
    managed_busy: bool,
    reserved: Result<Vec<RootSnapshot>, String>,
}

/// Route every shell Files message here while the managed runtime is installed.
/// In particular Completed may immediately schedule the next automatic sync.
pub fn update_with_managed_admission(
    state: &mut State,
    message: Message,
    managed_busy: bool,
    reserved: Result<Vec<RootSnapshot>, String>,
) -> Task<Message> {
    state.managed_admission = Some(Admission {
        context: state.context.clone(),
        managed_busy,
        reserved,
    });
    update(state, message)
}

/// Fresh core inventory, including durable setup not yet visible as an active row.
/// Unknown/unreadable pending state is an error, never an empty ownership list.
pub fn known_native_roots(state: &State) -> Result<Vec<PathBuf>, String> {
    if !is_quiescent(state) {
        return Err("Native folder work is still finishing".into());
    }
    let context = state
        .context
        .as_ref()
        .ok_or("Native folder account is unavailable")?;
    known_native_roots_at(context, SyncEngine::default_config_dir())
}

fn known_native_roots_at(context: &Context, config: PathBuf) -> Result<Vec<PathBuf>, String> {
    let engine = open_engine(context, config)?;
    let mut roots = engine
        .sets()
        .iter()
        .map(|set| set.local_root.clone())
        .collect::<Vec<_>>();
    roots.extend(
        engine
            .pending_creations()
            .map_err(|error| error.to_string())?
            .into_iter()
            .map(|pending| pending.set.local_root),
    );
    roots.sort();
    roots.dedup();
    Ok(roots)
}

pub(super) fn check_owner(state: &State) -> Result<(), String> {
    let Some(admission) = &state.managed_admission else {
        return Ok(());
    };
    if admission.context != state.context {
        return Err(
            "Folder ownership changed. Refresh before starting another folder operation.".into(),
        );
    }
    if admission.managed_busy {
        return Err(
            "An application folder operation is still finishing. Try again when it closes.".into(),
        );
    }
    Ok(())
}

pub(super) fn check(state: &State, operation: &Operation) -> Result<(), String> {
    // Discovery remains usable before managed inventory has loaded. It neither
    // attaches a local folder nor applies data. Its successor sync re-enters here.
    if matches!(operation, Operation::Load | Operation::Poll) {
        return Ok(());
    }
    let Some(admission) = &state.managed_admission else {
        // Existing native-only consumers/tests do not install this shell adapter.
        return Ok(());
    };
    check_owner(state)?;
    // These operations only retire local native configuration; an unreadable
    // managed inventory must not prevent stopping the native writer.
    if matches!(
        operation,
        Operation::Enabled(_, false) | Operation::Remove(_) | Operation::CancelCreation(_)
    ) {
        return Ok(());
    }
    let reserved = admission.reserved.as_ref().map_err(|error| format!("Application folder ownership is unavailable: {error}. Refresh before starting folder work."))?;
    let selected: Vec<&std::path::Path> = match operation {
        Operation::Save(draft) => vec![
            draft
                .folder
                .as_deref()
                .ok_or("Choose a local folder first")?,
        ],
        Operation::Sync(sets) | Operation::SyncAll(sets) => {
            sets.iter().map(|set| set.local_root.as_path()).collect()
        }
        Operation::Enabled(set, _) | Operation::ConfirmAccount(set) | Operation::Mode(set, _) => {
            vec![set.local_root.as_path()]
        }
        Operation::RetryCreation(pending) | Operation::ConfirmCreation(pending) => {
            vec![pending.set.local_root.as_path()]
        }
        Operation::Load | Operation::Poll | Operation::Remove(_) | Operation::CancelCreation(_) => {
            Vec::new()
        }
    };
    check_roots(&selected, reserved)
}

fn check_roots(selected: &[&std::path::Path], reserved: &[RootSnapshot]) -> Result<(), String> {
    let held = reserved
        .iter()
        .map(|snapshot| {
            let proof = RootProof::open_existing(snapshot.selected_path())
                .map_err(|error| error.to_string())?;
            proof
                .verify_snapshot(snapshot)
                .map_err(|error| error.to_string())?;
            Ok(proof)
        })
        .collect::<Result<Vec<_>, String>>()?;
    for path in selected {
        let proof = RootProof::open_existing(path).map_err(|error| error.to_string())?;
        for other in &held {
            if proof.overlaps(other).map_err(|error| error.to_string())? {
                return Err("This native folder overlaps a reserved application folder. Stop one owner explicitly before changing its use; no files were changed.".into());
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn busy_gate_blocks_direct_admission_and_still_consumes_owned_completion() {
        let mut state = super::super::tests::ready();
        let owned = admit(&mut state, "Owned prior operation", true).unwrap();
        let task = update_with_managed_admission(
            &mut state,
            Message::Completed(owned, Err("Owned completion error".into())),
            true,
            Ok(Vec::new()),
        );
        assert_eq!(task.units(), 0);
        assert!(is_quiescent(&state));
        assert_eq!(state.error.as_deref(), Some("Owned completion error"));
        assert!(admit(&mut state, "Sharing folder", true).is_none());
        assert!(is_quiescent(&state));
        assert!(check(&state, &Operation::Load).is_ok());
    }

    #[test]
    fn native_inventory_includes_durable_orphan_setup_not_only_visible_rows() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path().canonicalize().unwrap();
        let config = root.join("config");
        let folder = root.join("native-folder");
        std::fs::create_dir(&folder).unwrap();
        let mut engine = SyncEngine::open(config.clone()).unwrap();
        engine
            .add_set("Owned offline setup", folder.clone(), vec![])
            .unwrap();
        drop(engine);
        // Model interruption after the real core created its durable intent,
        // before the matching visible configuration row was retained.
        let path = config.join("config.json");
        let mut saved: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        saved["sets"] = serde_json::json!([]);
        std::fs::write(&path, serde_json::to_vec_pretty(&saved).unwrap()).unwrap();
        let context = super::super::tests::ready().context.unwrap();
        assert_eq!(
            known_native_roots_at(&context, config).unwrap(),
            vec![folder]
        );
    }

    #[test]
    fn managed_reservation_rejects_equal_and_nested_native_roots() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path().canonicalize().unwrap();
        let reserved = root.join("managed");
        let nested = reserved.join("nested");
        let other = root.join("native");
        std::fs::create_dir_all(&nested).unwrap();
        std::fs::create_dir(&other).unwrap();
        let proof = RootProof::open_existing(&reserved).unwrap();
        let snapshot = proof.snapshot().clone();
        assert!(check_roots(&[&reserved], std::slice::from_ref(&snapshot)).is_err());
        assert!(check_roots(&[&nested], std::slice::from_ref(&snapshot)).is_err());
        assert!(check_roots(&[&root], std::slice::from_ref(&snapshot)).is_err());
        assert!(check_roots(&[&other], std::slice::from_ref(&snapshot)).is_ok());
        std::fs::rename(&reserved, root.join("moved")).unwrap();
        std::fs::create_dir(&reserved).unwrap();
        assert!(
            check_roots(&[&other], &[snapshot]).is_err(),
            "replaced reservation must not become empty ownership"
        );
    }

    #[test]
    fn unknown_managed_inventory_blocks_work_but_not_bootstrap_or_retirement() {
        let mut state = super::super::tests::ready();
        let set = state.snapshot.as_ref().unwrap().sets[0].clone();
        state.managed_admission = Some(Admission {
            context: state.context.clone(),
            managed_busy: false,
            reserved: Err("owned unreadable inventory".into()),
        });
        assert!(check(&state, &Operation::Load).is_ok());
        assert!(check(&state, &Operation::Poll).is_ok());
        assert!(check(&state, &Operation::Sync(vec![set.clone()])).is_err());
        assert!(check(&state, &Operation::Mode(set.clone(), SyncMode::SendOnly)).is_err());
        assert!(check(&state, &Operation::Enabled(set.clone(), false)).is_ok());
        assert!(check(&state, &Operation::Remove(set)).is_ok());
    }
}
