use super::*;

const OPERATION: &str = "Saving device name";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Action {
    Open,
    Save,
    Cancel,
}

const UNCERTAIN: &str =
    "Could not confirm the rename. Check the current device name before trying again.";

#[derive(Clone, Debug)]
pub enum Failure {
    Known(String),
    Uncertain,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Attempt {
    pub(super) binding: DeviceDetailsBinding,
    name: String,
}

#[derive(Clone, Debug)]
pub(super) struct Readback {
    pub(super) attempt: Attempt,
    outcome: Result<(), Failure>,
    pub(super) parked: bool,
}

#[derive(Clone, Debug)]
pub(super) struct Draft {
    binding: DeviceDetailsBinding,
    name: String,
    error: Option<String>,
}

pub(super) fn field_id(binding: &DeviceDetailsBinding) -> String {
    format!("{}:name-field", device_details_launcher_id(binding))
}

fn action_id(binding: &DeviceDetailsBinding, action: Action) -> String {
    format!("{}:rename:{action:?}", device_details_launcher_id(binding))
}

pub(super) fn value<'a>(state: &'a State, binding: &DeviceDetailsBinding) -> Option<&'a str> {
    state
        .device_name_draft
        .as_ref()
        .filter(|draft| &draft.binding == binding)
        .map(|draft| draft.name.as_str())
}

pub(super) fn problem(name: &str) -> Option<&'static str> {
    if name.trim().is_empty() {
        Some("Enter a device name.")
    } else if name.trim().len() > 256 {
        Some("Use a device name of 256 UTF-8 bytes or fewer.")
    } else {
        None
    }
}

fn current(state: &State, binding: &DeviceDetailsBinding) -> bool {
    device_details_current(state, binding)
        && device_inspection::active_binding(state) == Some(binding)
}

fn provider_ready(state: &State, binding: &DeviceDetailsBinding) -> bool {
    state.service_runtime.is_some()
        && state.feature_context.as_ref().is_some_and(|context| {
            context.account_id == binding.account_id
                && context.generation == binding.generation
                && Some(context.endpoint.port) == state.ipc_port
        })
}

pub(super) fn editing(state: &State, binding: &DeviceDetailsBinding) -> bool {
    current(state, binding)
        && state.device_name_readback.is_none()
        && value(state, binding).is_some()
}

pub(super) fn enabled(state: &State, binding: &DeviceDetailsBinding, action: Action) -> bool {
    if !current(state, binding) {
        return false;
    }
    match action {
        Action::Open => state.device_name_draft.is_none(),
        Action::Cancel => value(state, binding).is_some(),
        Action::Save => {
            editing(state, binding)
                && provider_ready(state, binding)
                && value(state, binding).is_some_and(|name| problem(name).is_none())
        }
    }
}

pub(super) fn reconcile(state: &mut State) {
    if let Some(draft) = &state.device_name_draft {
        let binding = &draft.binding;
        if device_inspection::active_binding(state) != Some(binding)
            || binding.account_id != state.public_key
            || binding.generation != state.feature_generation
            || (state.device_name_saving.is_none()
                && request_snapshot_current(state)
                && !device_details_current(state, binding))
        {
            state.device_name_draft = None;
        }
    }
}

pub(super) fn edit(
    state: &mut State,
    binding: DeviceDetailsBinding,
    name: String,
) -> Task<Message> {
    if editing(state, &binding)
        && let Some(draft) = &mut state.device_name_draft
    {
        draft.name = name;
        draft.error = None;
    }
    Task::none()
}

pub(super) fn act(
    state: &mut State,
    binding: DeviceDetailsBinding,
    action: Action,
) -> Task<Message> {
    if !enabled(state, &binding, action) {
        return Task::none();
    }
    match action {
        Action::Open => {
            let Some(device) = state
                .snapshot
                .devices
                .iter()
                .find(|device| device.id == binding.device_id)
            else {
                return Task::none();
            };
            let focus = field_id(&binding);
            state.device_name_draft = Some(Draft {
                binding,
                name: device.name.clone(),
                error: None,
            });
            keyboard::focus(focus)
        }
        Action::Cancel => {
            state.device_name_draft = None;
            keyboard::focus(action_id(&binding, Action::Open))
        }
        Action::Save => {
            let Some(context) = state.feature_context.clone() else {
                return Task::none();
            };
            let Some(name) = value(state, &binding).map(|name| name.trim().to_owned()) else {
                return Task::none();
            };
            let attempt = Attempt {
                binding: binding.clone(),
                name: name.clone(),
            };
            state.device_name_saving = Some(attempt.clone());
            let request = rename(context, binding.device_id.clone(), name);
            begin_management_operation(
                state,
                OPERATION,
                Task::perform(request, move |result| {
                    Message::RenamedDevice(attempt.clone(), result)
                }),
            )
        }
    }
}

async fn rename(
    context: features::Context,
    device_id: String,
    name: String,
) -> Result<(), Failure> {
    let client = centeral_sdk::Client::connect_to_endpoint(UI_APP_ID, context.endpoint)
        .await
        .map_err(|e| Failure::Known(e.to_string()))?;
    let (account, _) = client
        .identity()
        .await
        .map_err(|e| Failure::Known(e.to_string()))?;
    if account != context.account_id {
        return Err(Failure::Known(
            "The active account changed. Reopen device details.".into(),
        ));
    }
    client
        .register_app(
            "Centeral",
            vec!["centeral.management".into(), "centeral.device".into()],
        )
        .await
        .map_err(|e| Failure::Known(e.to_string()))?;
    client
        .rename_device(&device_id, name)
        .await
        .map_err(|error| match error {
            centeral_sdk::Error::Rejected { message, .. } => Failure::Known(message),
            centeral_sdk::Error::NotRunning => {
                Failure::Known("The local provider is unavailable.".into())
            }
            _ => Failure::Uncertain,
        })
}

pub(super) fn finish(
    state: &mut State,
    attempt: Attempt,
    result: Result<(), Failure>,
) -> Task<Message> {
    let binding = &attempt.binding;
    if state.device_name_saving.as_ref() != Some(&attempt) {
        return Task::none();
    }
    state.device_name_saving = None;
    if state.pending_operation != Some(OPERATION) {
        return Task::none();
    }
    state.pending_operation = None;
    if !snapshot_context_active(state)
        || state.public_key != binding.account_id
        || state.feature_generation != binding.generation
    {
        return Task::none();
    }
    let selected = device_inspection::active_binding(state) == Some(binding);
    let restarting = state.feature_retirement == Some(FeatureRetirement::RestartProvider);
    if let Err(Failure::Known(reason)) = &result
        && !restarting
        && selected
    {
        if let Some(draft) = &mut state.device_name_draft
            && &draft.binding == binding
        {
            draft.error = Some(reason.clone());
        }
        return keyboard::focus_if_present(field_id(binding));
    }
    state.status = Some(feedback(&result));
    state.device_name_readback = Some(Readback {
        attempt,
        outcome: result,
        parked: restarting,
    });
    if restarting {
        return Task::none();
    }
    invalidate_snapshot(state, false);
    request_snapshot(state)
}

fn feedback(result: &Result<(), Failure>) -> (String, bool) {
    match result {
        Ok(()) => ("Device name saved".into(), true),
        Err(Failure::Known(reason)) => (format!("Could not rename the device: {reason}"), false),
        Err(Failure::Uncertain) => (UNCERTAIN.into(), false),
    }
}

pub(super) fn restarted(state: &mut State) -> Option<Task<Message>> {
    let readback = state.device_name_readback.as_mut()?;
    if !readback.parked {
        return None;
    }
    let old = &readback.attempt.binding;
    if old.account_id != state.public_key {
        state.device_name_readback = None;
        return None;
    }
    // Carry only a read of the original ID across a provider restart. A new edit requires a fresh action.
    let selected = state.device_inspection.as_ref() == Some(old)
        || state.modal.as_ref() == Some(&Modal::DeviceDetails(old.clone()));
    readback.parked = false;
    readback.attempt.binding.generation = state.feature_generation;
    let refreshed = readback.attempt.binding.clone();
    state.status = Some(feedback(&readback.outcome));
    if selected {
        device_inspection::enter(state, refreshed);
    }
    state.device_name_draft = None;
    invalidate_snapshot(state, false);
    Some(request_snapshot(state))
}

pub(super) fn after_snapshot(state: &mut State) -> Task<Message> {
    if state
        .device_name_readback
        .as_ref()
        .is_some_and(|readback| readback.parked)
    {
        return Task::none();
    }
    let Some(readback) = state.device_name_readback.take() else {
        return Task::none();
    };
    let binding = readback.attempt.binding;
    if !request_snapshot_current(state)
        || state.public_key != binding.account_id
        || state.feature_generation != binding.generation
    {
        return Task::none();
    }
    let mut rows = state
        .snapshot
        .devices
        .iter()
        .filter(|device| device.id == binding.device_id && !device.revoked);
    let row = rows.next().filter(|_| rows.next().is_none());
    let uncertain = matches!(readback.outcome, Err(Failure::Uncertain));
    let observed = row.is_some_and(|device| device.name == readback.attempt.name);
    if uncertain {
        state.status = Some(if observed {
            (
                "Current device name matches the requested name".into(),
                true,
            )
        } else if row.is_some() {
            (
                "The current device name differs from the requested name.".into(),
                false,
            )
        } else {
            ("The device is no longer available to check.".into(), false)
        });
    }
    if device_inspection::active_binding(state) != Some(&binding) {
        return Task::none();
    }
    if device_details_current(state, &binding) {
        if uncertain
            && !observed
            && let Some(draft) = &mut state.device_name_draft
            && draft.binding == binding
        {
            draft.error = Some("The current device name differs from the requested name. Review the name before saving again.".into());
            return keyboard::focus_if_present(field_id(&binding));
        }
        return update_inner(state, Message::CloseModal);
    }
    let close = update_inner(state, Message::CloseModal);
    if binding.origin == Tab::Overview {
        close.chain(keyboard::focus_if_present("devices-search"))
    } else {
        close
    }
}

fn control<'a>(
    state: &State,
    binding: &DeviceDetailsBinding,
    action: Action,
    label: &'static str,
) -> Element<'a, Message> {
    let message =
        enabled(state, binding, action).then(|| Message::DeviceNameAction(binding.clone(), action));
    management::control(
        state,
        action_id(binding, action),
        label.to_owned(),
        semantics::Metadata::button(),
        message.clone(),
        button(label)
            .style(if action == Action::Save {
                primary_button_style
            } else {
                secondary_link_style
            })
            .on_press_maybe(message),
    )
}

pub(super) fn view<'a>(state: &'a State, binding: &DeviceDetailsBinding) -> Element<'a, Message> {
    let Some(draft) = state
        .device_name_draft
        .as_ref()
        .filter(|draft| &draft.binding == binding)
    else {
        return control(state, binding, Action::Open, "Rename device");
    };
    let target = binding.clone();
    let input = text_input("Device name", &draft.name)
        .id(field_id(binding))
        .style(text_input_style)
        .on_input(move |name| Message::EditedDeviceName(target.clone(), name))
        .on_submit_maybe(
            enabled(state, binding, Action::Save)
                .then(|| Message::DeviceNameAction(binding.clone(), Action::Save)),
        );
    let mut form = iced::widget::column![field(
        "Device name",
        semantics::fields::input(
            state,
            semantics::fields::FieldId::EditedDeviceName(binding.clone()),
            input
        )
    )]
    .spacing(8);
    let guidance =
        "Renaming can change the readable DNS alias. The stable hostname stays the same.";
    form = form.push(management::guidance(
        "device-rename-help",
        guidance.into(),
        text(guidance).size(12).style(muted_text_style),
    ));
    let provider_error = (!provider_ready(state, binding)).then(|| {
        state
            .feature_error
            .as_deref()
            .unwrap_or("Waiting for the local provider.")
    });
    if let Some(reason) = problem(&draft.name)
        .or(draft.error.as_deref())
        .or(provider_error)
    {
        form = form.push(management::guidance(
            "device-rename-error",
            reason.to_owned(),
            text(reason).size(13).wrapping(text::Wrapping::WordOrGlyph),
        ));
    }
    form.push(
        row![
            control(state, binding, Action::Save, "Save"),
            control(state, binding, Action::Cancel, "Cancel")
        ]
        .spacing(8),
    )
    .into()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn device_name_validation_matches_trimmed_provider_bytes() {
        assert!(problem(" \t\n").is_some());
        assert!(problem(&format!("  {}  ", "é".repeat(128))).is_none());
        assert!(problem(&format!("{}x", "é".repeat(128))).is_some());
    }

    #[tokio::test]
    async fn device_name_isolated_current_device_survives_provider_restart() {
        let temp = tempfile::tempdir().unwrap();
        let store = temp.path().join("provider");
        let endpoint_path = temp.path().join("endpoint.json");
        let seed = [0x62; 32];
        let account = hex::encode(peeroxide::KeyPair::from_seed(seed).public_key);
        let mut original = None;
        for restarting in [false, true] {
            let owner = service::start_with_pairing_identity_at(
                store.clone(),
                None,
                Some(account.clone()),
                Some(seed),
                &endpoint_path,
            )
            .await
            .unwrap();
            let endpoint = serde_json::from_slice(&std::fs::read(&endpoint_path).unwrap()).unwrap();
            let context = features::Context {
                account_id: account.clone(),
                generation: 1 + u64::from(restarting),
                endpoint,
                config_dir: temp.path().to_path_buf(),
            };
            let snapshot = service::load_ui_snapshot_with_seed(&store, &seed).unwrap();
            let device = snapshot
                .devices
                .into_iter()
                .find(|device| device.current && !device.revoked)
                .unwrap();
            if restarting {
                assert_eq!(Some(&device.id), original.as_ref());
                assert_eq!(device.name, "Fixture workstation");
            } else {
                original = Some(device.id.clone());
                let mut wrong = context.clone();
                wrong.account_id = "different-account".into();
                assert!(matches!(
                    rename(wrong, device.id.clone(), "Wrong name".into()).await,
                    Err(Failure::Known(_))
                ));
                rename(context, device.id.clone(), "Fixture workstation".into())
                    .await
                    .unwrap();
                let saved = service::load_ui_snapshot_with_seed(&store, &seed).unwrap();
                assert!(saved.devices.iter().any(|row| row.id == device.id
                    && row.current
                    && !row.revoked
                    && row.name == "Fixture workstation"));
            }
            owner.shutdown().await;
        }
    }
}
