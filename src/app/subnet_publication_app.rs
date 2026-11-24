//! Finite local publication actions attached to the existing subnet lifecycle.
use super::*;
use centeral::service::{
    DeviceSubnetPublication, DeviceSubnetPublicationReview, DeviceSubnetWithdrawalError,
    DeviceSubnetWithdrawalReview,
};
use iced::widget::{column, scrollable, text_input};

#[derive(Clone)]
pub(crate) enum Review {
    #[cfg(test)]
    Preview(DeviceSubnetPublication),
    Save(DeviceSubnetPublicationReview, DeviceSubnetPublication),
    Withdraw(
        DeviceSubnetWithdrawalReview,
        DeviceSubnetPublication,
        DeviceSubnetPublication,
    ),
}
impl Review {
    fn publication(&self) -> &DeviceSubnetPublication {
        match self {
            Self::Save(_, value) | Self::Withdraw(_, _, value) => value,
            #[cfg(test)]
            Self::Preview(value) => value,
        }
    }
}
#[derive(Clone, Debug)]
pub(crate) enum Intent {
    Edit,
    Prefix(usize, String),
    AddPrefix,
    RemovePrefix(usize),
    Validity(u64),
    Review,
    Withdraw,
    Confirm,
    Cancel,
    Send(DeviceSubnetPublication),
    Recover,
}
#[derive(Clone)]
pub(crate) enum Message {
    #[cfg(test)]
    Preview(Stamp, Intent),
    Action(Stamp, Intent),
    Finished(Stamp, std::result::Result<Outcome, Failure>),
}
#[derive(Clone)]
pub(crate) enum Outcome {
    Reviewed(Review),
    Saved(DeviceSubnetPublication),
    Sent,
    Recovered(Option<DeviceSubnetPublication>),
}
#[derive(Clone)]
pub(crate) struct Failure {
    error: String,
    uncertain: bool,
}
#[derive(Clone, PartialEq, Eq)]
pub(crate) struct FieldTarget {
    stamp: Stamp,
    index: usize,
}
impl FieldTarget {
    pub(crate) fn keyboard_id(&self) -> String {
        format!(
            "subnet-prefix:{}:{}:{}:{}",
            self.stamp.context.account,
            self.stamp.context.provider_generation,
            self.stamp.context.router,
            self.index
        )
    }
    pub(crate) fn value<'a>(&self, app: &'a AppState) -> &'a str {
        app.subnets
            .publication
            .as_ref()
            .filter(|s| s.stamp == self.stamp)
            .and_then(|s| s.draft.as_ref())
            .and_then(|d| d.get(self.index))
            .map(String::as_str)
            .unwrap_or("")
    }
    pub(crate) fn enabled(&self, app: &AppState) -> bool {
        app.subnets
            .publication
            .as_ref()
            .filter(|s| s.stamp == self.stamp)
            .is_some_and(|s| {
                allowed(
                    app,
                    &ui_message(s, Intent::Prefix(self.index, String::new())),
                )
            })
    }
    pub(crate) fn resolve(self, app: &AppState, value: String) -> Option<AppMessage> {
        if !self.enabled(app) {
            return None;
        }
        let state = app.subnets.publication.as_ref()?;
        Some(AppMessage::Subnets(super::Message::Publication(
            ui_message(state, Intent::Prefix(self.index, value)),
        )))
    }
}
#[derive(Clone, Copy, PartialEq, Eq)]
enum Work {
    Review,
    Save,
    Send,
    Recover,
}
struct Pending {
    stamp: Stamp,
    work: Work,
    expected: Option<DeviceSubnetPublication>,
    discard: bool,
}
pub(super) struct State {
    stamp: Stamp,
    label: String,
    loaded: bool,
    saved: Option<DeviceSubnetPublication>,
    draft: Option<Vec<String>>,
    validity_ms: u64,
    review: Option<Review>,
    pending: Option<Pending>,
    debt: Option<DeviceSubnetPublication>,
    notice: Option<String>,
    error: Option<String>,
    retiring: bool,
    #[cfg(test)]
    preview: bool,
}
impl State {
    pub(super) fn new(context: Context, label: String) -> Self {
        Self {
            stamp: Stamp {
                context,
                sequence: 0,
            },
            label,
            loaded: false,
            saved: None,
            draft: None,
            validity_ms: 3_600_000,
            review: None,
            pending: None,
            debt: None,
            notice: None,
            error: None,
            retiring: false,
            #[cfg(test)]
            preview: false,
        }
    }
    pub(super) fn snapshot_stamp(&self) -> Stamp {
        self.stamp.clone()
    }
    pub(super) fn observe(&mut self, stamp: &Stamp, status: Option<&DeviceSubnetStatus>) {
        if stamp != &self.stamp {
            return;
        }
        // A snapshot cannot settle entered work or its uncertain write.
        if self.pending.is_some() || self.debt.is_some() || self.review.is_some() {
            return;
        }
        let next = status.and_then(|s| s.publication.clone());
        if self.saved != next {
            self.notice = None;
            self.error = None;
            if let Some(sequence) = self.stamp.sequence.checked_add(1) {
                self.stamp.sequence = sequence;
            } else {
                self.retiring = true;
            }
        }
        self.loaded = status.is_some();
        self.saved = next;
    }
    pub(super) fn quiescent(&self) -> bool {
        self.pending.is_none() && self.debt.is_none()
    }
    pub(super) fn retire(&mut self) {
        self.retiring = true;
        self.review = None;
        self.draft = None;
        if let Some(pending) = &mut self.pending {
            pending.discard = pending.work == Work::Review;
        }
    }
    pub(super) fn owed(&self) -> bool {
        !self.quiescent()
    }
    pub(super) fn cleanup_error(&self) -> Option<&str> {
        self.debt.as_ref().map(|_| {
            self.error
                .as_deref()
                .unwrap_or("Saved subnet settings need recovery")
        })
    }
    fn advance(&mut self) {
        if let Some(sequence) = self.stamp.sequence.checked_add(1) {
            self.stamp.sequence = sequence;
        } else {
            self.retiring = true;
        }
    }
    fn begin(&mut self, work: Work, expected: Option<DeviceSubnetPublication>) -> Option<Stamp> {
        if self.pending.is_some() {
            return None;
        }
        self.stamp.sequence = self.stamp.sequence.checked_add(1)?;
        self.error = None;
        self.pending = Some(Pending {
            stamp: self.stamp.clone(),
            work,
            expected,
            discard: false,
        });
        Some(self.stamp.clone())
    }
    fn finish(&mut self, stamp: &Stamp, result: std::result::Result<Outcome, Failure>) {
        if !self.pending.as_ref().is_some_and(|p| p.stamp == *stamp) {
            return;
        }
        let pending = self
            .pending
            .take()
            .expect("matched pending publication action");
        if let Some(sequence) = self.stamp.sequence.checked_add(1) {
            self.stamp.sequence = sequence;
        } else {
            self.retiring = true;
        }
        if pending.discard {
            return;
        }
        match result {
            Ok(Outcome::Reviewed(review)) if !self.retiring => self.review = Some(review),
            Ok(Outcome::Reviewed(_)) => {}
            Ok(Outcome::Saved(value)) => {
                self.notice = Some(if value.withdrawn {
                    "Withdrawal saved on this computer. Not sent to any device. Existing subnet cleanup may still be pending."
                } else { "Saved on this computer. Not sent to any device. Existing subnet cleanup may still be pending." }.into());
                self.saved = Some(value);
                self.loaded = true;
                self.draft = None;
            }
            Ok(Outcome::Sent) => {
                self.notice = Some(format!(
                    "Send to {} completed locally. Receipt and approval are unconfirmed; other devices were not notified.",
                    self.label
                ))
            }
            Ok(Outcome::Recovered(value)) => {
                self.notice = Some(if value.as_ref() == self.debt.as_ref() {
                    "Reviewed settings recovered on this computer. Not sent. Existing subnet cleanup may still be pending."
                } else { "Local settings recovered. The reviewed change was not confirmed as saved; inspect the current settings before trying again." }.into());
                self.saved = value;
                self.loaded = true;
                self.debt = None;
                self.draft = None;
            }
            Err(failure) => {
                if failure.uncertain {
                    self.debt = pending.expected;
                }
                self.error = Some(failure.error);
            }
        }
    }
}
fn publication_expiry(value: u64) -> String {
    if value <= super::super::super::unix_millis() {
        "Expired; local withdrawal remains available".into()
    } else {
        expiry(value)
    }
}
fn ordinary(error: String) -> Failure {
    Failure {
        error,
        uncertain: false,
    }
}
fn prefixes(draft: &[String]) -> Result<Vec<Ipv4Prefix>> {
    if draft.is_empty() || draft.len() > 64 {
        return Err("Enter between 1 and 64 subnet prefixes".into());
    }
    draft
        .iter()
        .map(|value| {
            value
                .trim()
                .parse()
                .map_err(|_| "Use canonical IPv4 CIDRs, for example 192.168.30.0/24".into())
        })
        .collect()
}
pub(super) fn allowed(app: &AppState, message: &Message) -> bool {
    #[cfg(test)]
    if let Message::Preview(stamp, _) = message {
        return app.subnets.publication.as_ref().is_some_and(|s| {
            s.preview && s.stamp == *stamp && visible_detail(app, &stamp.context)
        });
    }
    let Message::Action(stamp, intent) = message else {
        return false;
    };
    let Some(state) = &app.subnets.publication else {
        return false;
    };
    if stamp != &state.stamp {
        return false;
    }
    if matches!(intent, Intent::Recover) {
        return state.debt.is_some()
            && state.pending.is_none()
            && app.public_key == stamp.context.account;
    }
    if state.retiring || !visible(app, &stamp.context) || state.debt.is_some() {
        return false;
    }
    if state.pending.is_some() {
        return matches!(intent, Intent::Cancel)
            && state
                .pending
                .as_ref()
                .is_some_and(|p| p.work == Work::Review && !p.discard);
    }
    // Do not overlap another setup mutation. Connection and cleanup ownership
    // stays in the parent; a publication save never marks it joined.
    if app.subnets.model.as_ref().is_some_and(|m| {
        m.confirm_pending.is_some()
            || m.operation
                .as_ref()
                .is_some_and(|o| o.kind == ReviewKind::Setup)
    }) {
        return false;
    }
    match intent {
        Intent::Edit => state.loaded && state.review.is_none(),
        Intent::Prefix(index, _) | Intent::RemovePrefix(index) => {
            state.draft.as_ref().is_some_and(|d| *index < d.len()) && state.review.is_none()
        }
        Intent::AddPrefix => {
            state.draft.as_ref().is_some_and(|d| d.len() < 64) && state.review.is_none()
        }
        Intent::Validity(ms) => {
            [900_000, 3_600_000, 86_400_000].contains(ms)
                && state.draft.is_some()
                && state.review.is_none()
        }
        Intent::Review => state.draft.is_some() && state.review.is_none(),
        Intent::Withdraw => {
            state.saved.as_ref().is_some_and(|p| !p.withdrawn) && state.review.is_none()
        }
        Intent::Confirm => state.review.is_some(),
        Intent::Cancel => state.review.is_some() || state.draft.is_some(),
        Intent::Send(value) => {
            state.saved.as_ref() == Some(value) && state.draft.is_none() && state.review.is_none()
        }
        Intent::Recover => false,
    }
}
pub(super) fn update(owner: &mut Owner, message: Message) -> Task<super::Message> {
    #[cfg(test)]
    if matches!(message, Message::Preview(..)) {
        return Task::none();
    }
    let (Some(state), Some(controller)) = (&mut owner.publication, owner.controller.clone()) else {
        return Task::none();
    };
    let Message::Action(stamp, intent) = message else {
        if let Message::Finished(stamp, result) = message {
            state.finish(&stamp, result);
        }
        return Task::none();
    };
    if stamp != state.stamp {
        return Task::none();
    }
    match intent {
        Intent::Edit => {
            state.advance();
            state.draft = Some(
                state
                    .saved
                    .as_ref()
                    .filter(|p| !p.withdrawn)
                    .map(|p| p.prefixes.iter().copied().map(prefix_text).collect())
                    .unwrap_or_else(|| vec![String::new()]),
            );
            state.notice = None;
            state.error = None;
        }
        Intent::Prefix(index, value) => {
            if let Some(row) = state.draft.as_mut().and_then(|d| d.get_mut(index)) {
                *row = value;
            }
        }
        Intent::AddPrefix => {
            state.advance();
            if let Some(draft) = &mut state.draft
                && draft.len() < 64
            {
                draft.push(String::new());
            }
        }
        Intent::RemovePrefix(index) => {
            state.advance();
            if let Some(draft) = &mut state.draft
                && index < draft.len()
            {
                draft.remove(index);
            }
        }
        Intent::Validity(ms) => state.validity_ms = ms,
        Intent::Cancel => {
            state.advance();
            state.review = None;
            state.draft = None;
            if let Some(pending) = &mut state.pending
                && pending.work == Work::Review
            {
                pending.discard = true;
            }
        }
        Intent::Review => {
            let values = match state
                .draft
                .as_ref()
                .ok_or_else(|| "Subnet draft is absent".into())
                .and_then(|d| prefixes(d))
            {
                Ok(values) => values,
                Err(error) => {
                    state.error = Some(error);
                    return Task::none();
                }
            };
            let Some(expires) = super::super::super::unix_millis().checked_add(state.validity_ms)
            else {
                state.error = Some("Expiry is out of range".into());
                return Task::none();
            };
            let device = state.stamp.context.router.clone();
            let Some(stamp) = state.begin(Work::Review, None) else {
                return Task::none();
            };
            return task(stamp, async move {
                let review = controller
                    .review_subnet_publication(&device, values, expires)
                    .await
                    .map_err(ordinary)?;
                if review.device().map_err(ordinary)? != device {
                    return Err(ordinary("Reviewed device changed".into()));
                }
                let publication = review.publication().map_err(ordinary)?;
                Ok(Outcome::Reviewed(Review::Save(review, publication)))
            });
        }
        Intent::Withdraw => {
            let Some(stamp) = state.begin(Work::Review, None) else {
                return Task::none();
            };
            return task(stamp, async move {
                let review = controller
                    .review_local_subnet_withdrawal()
                    .await
                    .map_err(ordinary)?
                    .ok_or_else(|| {
                        ordinary(
                            "No saved settings need withdrawal. Refresh subnet information.".into(),
                        )
                    })?;
                let previous = review.previous().map_err(ordinary)?;
                let publication = review.publication().map_err(ordinary)?;
                Ok(Outcome::Reviewed(Review::Withdraw(
                    review,
                    previous,
                    publication,
                )))
            });
        }
        Intent::Confirm => {
            let Some(review) = state.review.take() else {
                return Task::none();
            };
            let expected = review.publication().clone();
            let Some(stamp) = state.begin(Work::Save, Some(expected.clone())) else {
                state.review = Some(review);
                return Task::none();
            };
            return task(stamp, async move {
                match review {
                    #[cfg(test)]
                    Review::Preview(_) => {
                        return Err(ordinary("Presentation-only review cannot be saved".into()));
                    }
                    Review::Save(review, _) => {
                        controller.save_subnet_publication(review).await.map_err(|error| Failure { uncertain: true,
                            error: format!("Save was not confirmed: {error}. Subnet admission may already be stopped. Recover saved settings before another change.") })?;
                    }
                    Review::Withdraw(review, _, _) => {
                        let result = controller.save_local_subnet_withdrawal(review).await.map_err(|error| match error {
                            DeviceSubnetWithdrawalError::Precondition(error) => ordinary(format!("Withdrawal was not entered: {error}")),
                            DeviceSubnetWithdrawalError::PersistenceUncertain(error) => Failure { uncertain: true,
                                error: format!("Local admission stopped; durable withdrawal is unconfirmed: {error}. Recover saved settings.") },
                        })?;
                        if result.publication != expected {
                            return Err(Failure {
                                uncertain: true,
                                error: "Withdrawal receipt differs; recover saved settings".into(),
                            });
                        }
                    }
                }
                Ok(Outcome::Saved(expected))
            });
        }
        Intent::Send(publication) => {
            if state.saved.as_ref() != Some(&publication) {
                return Task::none();
            }
            let device = state.stamp.context.router.clone();
            let Some(stamp) = state.begin(Work::Send, Some(publication.clone())) else {
                return Task::none();
            };
            return task(stamp, async move {
                controller.send_saved_subnet_publication(&device, publication.revision).await.map_err(|error|
                    ordinary(format!("Send was not confirmed: {error}. Saved settings are retained. Delivery may be uncertain; retry explicitly or refresh if settings changed.")))?;
                Ok(Outcome::Sent)
            });
        }
        Intent::Recover => {
            let Some(stamp) = state.begin(Work::Recover, state.debt.clone()) else {
                return Task::none();
            };
            return task(stamp, async move {
                controller
                    .recover_subnet_policy()
                    .await
                    .map(|status| Outcome::Recovered(status.publication))
                    .map_err(ordinary)
            });
        }
    }
    Task::none()
}
fn task(
    stamp: Stamp,
    future: impl std::future::Future<Output = std::result::Result<Outcome, Failure>> + Send + 'static,
) -> Task<super::Message> {
    Task::perform(async move { (stamp, future.await) }, |(stamp, result)| {
        super::Message::Publication(Message::Finished(stamp, result))
    })
}
pub(super) fn retry(owner: &mut Owner) -> Task<super::Message> {
    let Some(state) = owner
        .publication
        .as_ref()
        .filter(|p| p.debt.is_some() && p.pending.is_none())
    else {
        return Task::none();
    };
    update(owner, Message::Action(state.stamp.clone(), Intent::Recover))
}
fn ui_message(state: &State, intent: Intent) -> Message {
    #[cfg(test)]
    if state.preview {
        return Message::Preview(state.stamp.clone(), intent);
    }
    Message::Action(state.stamp.clone(), intent)
}
fn control<'a>(
    app: &'a AppState,
    state: &State,
    key: &str,
    label: &str,
    intent: Intent,
) -> Element<'a, AppMessage> {
    let message = ui_message(state, intent);
    let action =
        allowed(app, &message).then(|| AppMessage::Subnets(super::Message::Publication(message)));
    management::control(
        app,
        format!(
            "subnet-publication:{}:{}:{}:{key}",
            state.stamp.context.account,
            state.stamp.context.provider_generation,
            state.stamp.context.router
        ),
        label.into(),
        semantics::Metadata::button(),
        action.clone(),
        button(text(label.to_owned()).wrapping(text::Wrapping::WordOrGlyph))
            .padding([8, 12])
            .on_press_maybe(action),
    )
}
pub(super) fn view(app: &AppState) -> Element<'_, AppMessage> {
    let Some(state) = &app.subnets.publication else {
        return iced::widget::Space::new().into();
    };
    let wrap = |value: String| {
        text(value)
            .size(13)
            .width(Length::Fill)
            .wrapping(text::Wrapping::WordOrGlyph)
    };
    let mut body = column![text("This computer's subnet settings").size(16),
        wrap("Saving settings does not start a connection. Subnet access is experimental and not production-ready.".into())].spacing(8);
    if let Some(pending) = &state.pending {
        body = body.push(wrap(match pending.work {
            Work::Review => "Preparing settings review",
            Work::Save => "Saving local settings. This action must finish; stopping cannot undo saved changes.",
            Work::Send => "Finishing the original send. Stopping cannot recall a notice that may have been sent.",
            Work::Recover => "Recovering the original saved settings",
        }.into()));
        if pending.work == Work::Review && !pending.discard {
            body = body.push(control(app, state, "cancel", "Cancel", Intent::Cancel));
        }
    } else if state.debt.is_some() {
        body = body.push(control(
            app,
            state,
            "recover",
            "Recover saved settings",
            Intent::Recover,
        ));
    } else if let Some(review) = &state.review {
        let (value, title) = match review {
            Review::Save(_, value) => (value, "Review shared subnet settings"),
            #[cfg(test)]
            Review::Preview(value) => (value, "Review shared subnet settings"),
            Review::Withdraw(_, previous, _) => {
                (previous, "Withdraw this computer's subnet settings")
            }
        };
        body = body.push(wrap(title.into()));
        let mut details = column![wrap(format!("Selected device: {}", state.label))].spacing(6);
        for prefix in &value.prefixes {
            details = details.push(wrap(prefix_text(*prefix)));
        }
        details = details.push(wrap(format!("Expiry: {}", publication_expiry(value.expires_at_ms))))
            .push(wrap("Changing these settings stops local subnet admission, including sessions with other devices. Existing cleanup remains separate. Saving does not send a notice.".into()));
        body = body.push(scrollable(details).height(140)).push(
            column![
                control(app, state, "cancel", "Cancel", Intent::Cancel),
                control(
                    app,
                    state,
                    "confirm",
                    if review.publication().withdrawn {
                        "Withdraw locally"
                    } else {
                        "Save on this computer"
                    },
                    Intent::Confirm
                ),
            ]
            .spacing(8),
        );
    } else if let Some(draft) = &state.draft {
        body = body.push(wrap(
            "One canonical IPv4 CIDR per row. The complete list replaces the saved settings."
                .into(),
        ));
        let mut rows = column![].spacing(6);
        for (index, value) in draft.iter().enumerate() {
            let stamp = state.stamp.clone();
            let field = FieldTarget {
                stamp: stamp.clone(),
                index,
            };
            let input_enabled = field.enabled(app);
            let input = text_input("192.168.30.0/24", value)
                .id(field.keyboard_id())
                .on_input_maybe(input_enabled.then_some(move |value| {
                    AppMessage::Subnets(super::Message::Publication(ui_message(
                        state,
                        Intent::Prefix(index, value),
                    )))
                }));
            rows = rows
                .push(semantics::fields::input(
                    app,
                    semantics::fields::FieldId::SubnetPrefix(field),
                    input,
                ))
                .push(control(
                    app,
                    state,
                    &format!("remove-{index}"),
                    &format!("Remove prefix {}", index + 1),
                    Intent::RemovePrefix(index),
                ));
        }
        rows = rows.push(control(app, state, "add", "Add prefix", Intent::AddPrefix));
        body = body.push(scrollable(rows).height(130)).push(wrap(format!(
            "Validity: {} minutes",
            state.validity_ms / 60_000
        )));
        body = body.push(
            row![
                control(app, state, "15m", "15 min", Intent::Validity(900_000)),
                control(app, state, "1h", "1 hour", Intent::Validity(3_600_000)),
                control(app, state, "24h", "24 hours", Intent::Validity(86_400_000))
            ]
            .spacing(6),
        );
        body = body.push(
            column![
                control(app, state, "cancel", "Cancel", Intent::Cancel),
                control(app, state, "review", "Review settings", Intent::Review)
            ]
            .spacing(8),
        );
    } else if state.loaded {
        if let Some(saved) = &state.saved {
            if saved.withdrawn {
                body = body.push(wrap(
                    "Withdrawn on this computer. Delivery to other devices is unknown.".into(),
                ));
            } else {
                let mut rows = column![].spacing(6);
                for prefix in &saved.prefixes {
                    rows = rows.push(wrap(prefix_text(*prefix)));
                }
                body = body.push(scrollable(rows).height(100)).push(wrap(format!(
                    "Saved expiry: {}",
                    publication_expiry(saved.expires_at_ms)
                )));
            }
            let label = format!(
                "Send {}to {}",
                if saved.withdrawn {
                    "withdrawal "
                } else {
                    "settings "
                },
                state.label
            );
            body = body.push(control(
                app,
                state,
                "send",
                &label,
                Intent::Send(saved.clone()),
            ));
            if !saved.withdrawn {
                body = body.push(control(
                    app,
                    state,
                    "withdraw",
                    "Review local withdrawal",
                    Intent::Withdraw,
                ));
            }
        } else {
            body = body.push(wrap("No subnet settings saved on this computer.".into()));
        }
        body = body.push(control(app, state, "edit", "Edit settings", Intent::Edit));
        body = body.push(wrap("New settings and sends require a connected, authenticated linked device. Local withdrawal works offline after subnet setup.".into()));
    } else {
        body = body.push(wrap(
            "Complete subnet setup and refresh to manage saved settings.".into(),
        ));
    }
    if let Some(notice) = &state.notice {
        body = body.push(wrap(notice.clone()));
    }
    if let Some(error) = &state.error {
        body = body.push(wrap(error.clone()));
    }
    body.into()
}

#[cfg(test)]
#[derive(Clone, Copy)]
pub(crate) enum RenderProjection {
    Edit,
    Review,
    SendError,
    Withdrawn,
    Uncertain,
}
#[cfg(test)]
pub(crate) fn set_render_projection(
    app: &mut AppState,
    binding: &DeviceDetailsBinding,
    projection: RenderProjection,
) {
    super::set_render_projection(app, binding, super::RenderProjection::Prefix);
    let mut state = State::new(
        context(binding),
        "Studio desktop (bbbbbbbb...bbbbbbbb)".into(),
    );
    state.preview = true;
    state.loaded = true;
    let mut saved = DeviceSubnetPublication {
        revision: 7,
        prefixes: vec![
            "192.168.30.0/24".parse().unwrap(),
            "10.0.0.0/24".parse().unwrap(),
        ],
        expires_at_ms: super::super::super::unix_millis() + 3_600_000,
        withdrawn: false,
    };
    match projection {
        RenderProjection::Edit => {
            state.draft = Some(saved.prefixes.iter().copied().map(prefix_text).collect())
        }
        RenderProjection::Review => state.review = Some(Review::Preview(saved.clone())),
        RenderProjection::SendError => {
            state.error = Some(
                "Send was not confirmed. Saved settings are retained; retry explicitly.".into(),
            )
        }
        RenderProjection::Withdrawn => {
            saved.withdrawn = true;
            saved.prefixes.clear();
            saved.expires_at_ms = 0;
        }
        RenderProjection::Uncertain => {
            state.debt = Some(saved.clone());
            state.error = Some("Local admission stopped; durable withdrawal is unconfirmed. Recover saved settings.".into());
        }
    }
    state.saved = Some(saved);
    app.subnets.publication = Some(state);
}

#[cfg(test)]
mod tests {
    use super::*;
    fn state() -> State {
        State::new(
            Context {
                account: "account".into(),
                provider_generation: 3,
                router: "device".into(),
            },
            "Laptop".into(),
        )
    }
    fn publication(revision: u64) -> DeviceSubnetPublication {
        DeviceSubnetPublication {
            revision,
            prefixes: vec![
                "192.168.30.0/24".parse().unwrap(),
                "10.0.0.0/24".parse().unwrap(),
            ],
            expires_at_ms: 1000,
            withdrawn: false,
        }
    }
    #[test]
    fn closing_accepts_only_publication_completion_and_exact_delivery_drains() {
        let mut state = state();
        let stamp = state.begin(Work::Send, Some(publication(7))).unwrap();
        state.retire();
        let mut stale = stamp.clone();
        stale.sequence += 1;
        let late =
            super::super::Message::Publication(Message::Finished(stale.clone(), Ok(Outcome::Sent)));
        assert!(late.is_close_completion());
        state.finish(&stale, Ok(Outcome::Sent));
        assert!(!state.quiescent());
        for intent in [
            Intent::Edit,
            Intent::Review,
            Intent::Confirm,
            Intent::Cancel,
            Intent::Send(publication(7)),
        ] {
            assert!(
                !super::super::Message::Publication(Message::Action(stamp.clone(), intent))
                    .is_close_completion()
            );
        }
        assert!(
            !super::super::Message::Publication(Message::Preview(stamp.clone(), Intent::Confirm))
                .is_close_completion()
        );
        assert!(
            super::super::Message::Publication(Message::Finished(stamp.clone(), Ok(Outcome::Sent)))
                .is_close_completion()
        );
        state.finish(&stamp, Ok(Outcome::Sent));
        assert!(state.quiescent());
    }
    #[test]
    fn all_prefixes_survive_draft_parse_and_noncanonical_is_rejected() {
        let saved = publication(7);
        let draft: Vec<_> = saved.prefixes.iter().copied().map(prefix_text).collect();
        assert_eq!(prefixes(&draft).unwrap(), saved.prefixes);
        assert!(prefixes(&["192.168.30.1/24".into()]).is_err());
        assert!(prefixes(&[]).is_err());
    }
    #[test]
    fn retirement_waits_for_exact_send_delivery_and_status_cannot_settle_it() {
        let mut state = state();
        let value = publication(7);
        let stamp = state.begin(Work::Send, Some(value)).unwrap();
        state.retire();
        state.observe(&state.snapshot_stamp(), None);
        assert!(!state.quiescent());
        let mut stale = stamp.clone();
        stale.sequence += 1;
        state.finish(&stale, Ok(Outcome::Sent));
        assert!(!state.quiescent());
        state.finish(&stamp, Err(ordinary("delivery unknown".into())));
        assert!(state.quiescent());
        assert!(state.error.unwrap().contains("unknown"));
    }
    #[test]
    fn uncertain_save_keeps_exact_recovery_debt_after_retirement() {
        let mut state = state();
        let expected = publication(7);
        let stamp = state.begin(Work::Save, Some(expected.clone())).unwrap();
        state.retire();
        state.finish(
            &stamp,
            Err(Failure {
                error: "write uncertain".into(),
                uncertain: true,
            }),
        );
        assert!(!state.quiescent());
        state.observe(&state.snapshot_stamp(), None);
        assert_eq!(state.debt, Some(expected.clone()));
        let stamp = state.begin(Work::Recover, Some(expected.clone())).unwrap();
        state.finish(&stamp, Ok(Outcome::Recovered(Some(expected))));
        assert!(state.quiescent());
    }
    #[test]
    fn canceled_review_is_drained_without_creating_a_save_or_send() {
        let mut state = state();
        let stamp = state.begin(Work::Review, None).unwrap();
        state.retire();
        assert!(!state.quiescent());
        state.finish(&stamp, Err(ordinary("review unavailable".into())));
        assert!(state.quiescent());
        assert!(state.saved.is_none());
        assert!(state.notice.is_none());
    }
    #[test]
    fn send_failure_keeps_exact_saved_revision_for_explicit_retry() {
        let mut state = state();
        let value = publication(7);
        state.saved = Some(value.clone());
        let stamp = state.begin(Work::Send, Some(value.clone())).unwrap();
        state.finish(&stamp, Err(ordinary("peer closed after send".into())));
        assert_eq!(state.saved, Some(value));
        assert!(state.debt.is_none());
        assert!(state.pending.is_none());
    }
    #[test]
    fn late_snapshot_cannot_replace_a_saved_revision_or_its_send_intent() {
        let mut state = state();
        let older = state.snapshot_stamp();
        let value = publication(8);
        let stamp = state.begin(Work::Save, Some(value.clone())).unwrap();
        let during = state.snapshot_stamp();
        state.finish(&stamp, Ok(Outcome::Saved(value.clone())));
        state.observe(&older, None);
        state.observe(&during, None);
        assert_eq!(state.saved, Some(value));
        assert!(state.loaded);
    }
    #[test]
    fn structural_edit_invalidates_a_queued_field_target() {
        let mut state = state();
        state.draft = Some(vec!["first".into(), "second".into()]);
        let target = FieldTarget {
            stamp: state.snapshot_stamp(),
            index: 0,
        };
        state.draft.as_mut().unwrap().remove(0);
        state.advance();
        assert_ne!(target.stamp, state.snapshot_stamp());
        assert_eq!(state.draft.as_ref().unwrap(), &["second"]);
    }
}
