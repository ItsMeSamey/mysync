#![forbid(unsafe_code)]

use serde::{Deserialize, Serialize};
use std::collections::{BTreeSet, VecDeque};
use std::future::Future;
use std::time::{Duration, Instant};

pub const MAX_INPUT_BYTES: usize = 1024;
pub const MAX_PENDING_INPUTS: usize = 64;
pub const MAX_HELD_KEYS: usize = 64;
pub const POINTER_INTERVAL: Duration = Duration::from_millis(8);
pub const RELEASE_BUDGET: Duration = Duration::from_secs(2);
pub const INPUT_IDLE_TIMEOUT: Duration = Duration::from_secs(2);
pub const MAX_TEXT_BYTES: usize = 512;
pub const MAX_TEXT_SCALARS: usize = 128;

/// Supplied by the accepted authenticated session, never decoded from its payload.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ControlBinding {
    pub local_account: String,
    pub remote_account: String,
    pub session_id: String,
    pub generation: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum KeyState {
    Pressed,
    Released,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PointerButton {
    Left,
    Right,
    Middle,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ScrollAxis {
    Vertical,
    Horizontal,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum InputEvent {
    /// Normalized to the selected content rectangle, excluding letterboxing.
    PointerMove {
        x: u16,
        y: u16,
    },
    PointerButton {
        button: PointerButton,
        state: KeyState,
    },
    /// Linux evdev physical key code. Other hosts explicitly map supported codes.
    Key {
        code: u16,
        state: KeyState,
    },
    KeyRepeat {
        code: u16,
    },
    CommittedText {
        text: String,
    },
    /// Positive means down/right. No arbitrary smooth-motion accumulation.
    Scroll {
        axis: ScrollAxis,
        steps: i8,
    },
    /// Also pauses control. Later focus gain alone must not resume control.
    ReleaseAll,
    Resume,
    Heartbeat,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct InputPacket {
    pub sequence: u64,
    pub input: InputEvent,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct InputGrants {
    pub pointer: bool,
    pub keyboard: bool,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct InputCapabilities {
    pub committed_text: bool,
    pub key_repeat: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ControlStatus {
    Paused,
    Controlling,
    Failed,
    Closed,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum InputError {
    WrongSession,
    Closed,
    Sequence,
    InvalidEvent,
    NotGranted,
    KeysHeld,
    QueueFull,
    SequenceExhausted,
    Backend(String),
}

impl std::fmt::Display for InputError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::WrongSession => formatter.write_str("input belongs to another session"),
            Self::Closed => formatter.write_str("remote control is closed"),
            Self::Sequence => formatter.write_str("remote input sequence was interrupted"),
            Self::InvalidEvent => formatter.write_str("unsupported remote input"),
            Self::NotGranted => formatter.write_str("remote control was not granted"),
            Self::KeysHeld => {
                formatter.write_str("release physical keys before entering committed text")
            }
            Self::QueueFull => formatter.write_str("remote input queue is full"),
            Self::SequenceExhausted => formatter.write_str("remote input sequence is exhausted"),
            Self::Backend(message) => formatter.write_str(message),
        }
    }
}

impl std::error::Error for InputError {}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum BackendInput {
    PointerMove {
        x: u16,
        y: u16,
    },
    PointerButton {
        button: PointerButton,
        state: KeyState,
    },
    Key {
        code: u16,
        state: KeyState,
    },
    KeyRepeat {
        code: u16,
    },
    CommittedText {
        text: String,
    },
    Scroll {
        axis: ScrollAxis,
        steps: i8,
    },
}

/// Implementations must bound each OS call and retain their approved source/session.
pub trait InputSink {
    /// Retire an already-closed sink into release-only cleanup ownership.
    /// Implementations must drop capture/admission guards and credential-bearing
    /// closures, retaining only native release handles and pending input state.
    /// Do not clear held/transient inputs, issue new presses, or reopen admission.
    /// This synchronous hook must be bounded and safe to retry after an error.
    fn retire_for_cleanup(&mut self) -> Result<(), String> {
        Ok(())
    }

    fn capabilities(&self) -> InputCapabilities {
        InputCapabilities::default()
    }
    fn pending_transient(&self) -> usize {
        0
    }
    fn release_transient(&mut self) -> impl Future<Output = Result<(), String>> + Send {
        async { Ok(()) }
    }
    fn send(&mut self, input: BackendInput) -> impl Future<Output = Result<(), String>> + Send;
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ReleaseReport {
    pub errors: Vec<String>,
    pub unreleased_keys: usize,
    pub unreleased_buttons: usize,
    pub unreleased_transient: usize,
}

impl ReleaseReport {
    pub fn is_complete(&self) -> bool {
        self.errors.is_empty()
            && self.unreleased_keys == 0
            && self.unreleased_buttons == 0
            && self.unreleased_transient == 0
    }
}

/// Serial owner of one consented input session. This type spawns no detached tasks.
/// The session task must await shutdown before closing the platform session.
pub struct InputHost<S> {
    binding: ControlBinding,
    sink: S,
    grants: InputGrants,
    locally_enabled: bool,
    status: ControlStatus,
    sequence: u64,
    held_keys: BTreeSet<u16>,
    held_buttons: BTreeSet<PointerButton>,
    last_release: Option<ReleaseReport>,
    last_activity: Instant,
}

impl<S: InputSink> InputHost<S> {
    pub fn new(binding: ControlBinding, sink: S, grants: InputGrants) -> Self {
        Self {
            binding,
            sink,
            grants,
            locally_enabled: grants.pointer || grants.keyboard,
            status: ControlStatus::Paused,
            sequence: 0,
            held_keys: BTreeSet::new(),
            held_buttons: BTreeSet::new(),
            last_release: None,
            last_activity: Instant::now(),
        }
    }

    pub fn status(&self) -> ControlStatus {
        self.status
    }

    pub fn capabilities(&self) -> InputCapabilities {
        if self.grants.keyboard {
            self.sink.capabilities()
        } else {
            InputCapabilities::default()
        }
    }

    /// Retained even when apply returns Sequence/Backend. The UI must include
    /// incomplete cleanup in its close result and close the OS session.
    pub fn cleanup_report(&self) -> Option<&ReleaseReport> {
        self.last_release.as_ref()
    }

    pub fn held_count(&self) -> (usize, usize) {
        (self.held_keys.len(), self.held_buttons.len())
    }

    pub async fn apply(
        &mut self,
        authenticated: &ControlBinding,
        packet: InputPacket,
    ) -> Result<(), InputError> {
        // An event from another session must not disturb this session's held keys.
        if authenticated != &self.binding {
            return Err(InputError::WrongSession);
        }
        if matches!(self.status, ControlStatus::Closed | ControlStatus::Failed) {
            return Err(InputError::Closed);
        }
        if self.sequence.checked_add(1) != Some(packet.sequence) {
            self.status = ControlStatus::Failed;
            self.release_held().await;
            return Err(InputError::Sequence);
        }
        if !valid_event(&packet.input) {
            self.status = ControlStatus::Failed;
            self.release_held().await;
            return Err(InputError::InvalidEvent);
        }
        self.sequence = packet.sequence;
        self.last_activity = Instant::now();
        match &packet.input {
            InputEvent::ReleaseAll => {
                // Cancellation during release must not re-enable uncertain keys.
                self.status = ControlStatus::Failed;
                let report = self.release_held().await;
                if !report.is_complete() {
                    return Err(InputError::Backend(report.errors.join("; ")));
                }
                self.status = ControlStatus::Paused;
                return Ok(());
            }
            InputEvent::Resume => {
                if !self.locally_enabled {
                    return Err(InputError::NotGranted);
                }
                self.status = ControlStatus::Controlling;
                return Ok(());
            }
            InputEvent::Heartbeat => return Ok(()),
            _ if self.status != ControlStatus::Controlling => return Ok(()),
            _ => {}
        }

        let event = match packet.input {
            InputEvent::PointerMove { x, y } if self.grants.pointer => {
                BackendInput::PointerMove { x, y }
            }
            InputEvent::PointerButton { button, state } if self.grants.pointer => {
                match state {
                    KeyState::Pressed if !self.held_buttons.insert(button) => return Ok(()),
                    KeyState::Released if !self.held_buttons.contains(&button) => return Ok(()),
                    _ => {}
                }
                BackendInput::PointerButton { button, state }
            }
            InputEvent::Key { code, state } if self.grants.keyboard => {
                match state {
                    KeyState::Pressed if self.held_keys.contains(&code) => return Ok(()),
                    KeyState::Pressed if self.held_keys.len() >= MAX_HELD_KEYS => {
                        self.status = ControlStatus::Failed;
                        self.release_held().await;
                        return Err(InputError::InvalidEvent);
                    }
                    KeyState::Pressed => {
                        self.held_keys.insert(code);
                    }
                    KeyState::Released if !self.held_keys.contains(&code) => return Ok(()),
                    KeyState::Released => {}
                }
                BackendInput::Key { code, state }
            }
            InputEvent::Scroll { axis, steps } if self.grants.pointer => {
                BackendInput::Scroll { axis, steps }
            }
            InputEvent::KeyRepeat { code }
                if self.grants.keyboard
                    && self.sink.capabilities().key_repeat
                    && self.held_keys.contains(&code)
                    && !is_modifier(code) =>
            {
                BackendInput::KeyRepeat { code }
            }
            InputEvent::CommittedText { text }
                if self.grants.keyboard
                    && self.sink.capabilities().committed_text
                    && self.held_keys.is_empty() =>
            {
                BackendInput::CommittedText { text }
            }
            InputEvent::CommittedText { .. } if !self.held_keys.is_empty() => {
                self.status = ControlStatus::Failed;
                self.release_held().await;
                return Err(InputError::KeysHeld);
            }
            _ => {
                self.status = ControlStatus::Failed;
                self.release_held().await;
                return Err(InputError::NotGranted);
            }
        };
        // Record downs before awaiting: even an uncertain OS result needs release.
        // A cancelled send leaves the host non-admitting until owned teardown.
        self.status = ControlStatus::Failed;
        if let Err(error) = self.sink.send(event.clone()).await {
            self.release_held().await;
            return Err(InputError::Backend(error));
        }
        match event {
            BackendInput::Key {
                code,
                state: KeyState::Released,
            } => {
                self.held_keys.remove(&code);
            }
            BackendInput::PointerButton {
                button,
                state: KeyState::Released,
            } => {
                self.held_buttons.remove(&button);
            }
            _ => {}
        }
        self.status = ControlStatus::Controlling;
        Ok(())
    }

    /// Host-side pause cannot be undone by a remote Resume.
    pub async fn pause_locally(&mut self) -> ReleaseReport {
        self.locally_enabled = false;
        let after_release = match self.status {
            ControlStatus::Closed => ControlStatus::Closed,
            ControlStatus::Failed => ControlStatus::Failed,
            _ => ControlStatus::Paused,
        };
        self.status = if after_release == ControlStatus::Closed {
            ControlStatus::Closed
        } else {
            ControlStatus::Failed
        };
        let report = self.release_held().await;
        if report.is_complete() {
            self.status = after_release;
        }
        report
    }

    /// Only an explicit local UI action can re-enable a locally paused session.
    pub fn enable_locally(&mut self) -> Result<(), InputError> {
        if matches!(self.status, ControlStatus::Failed | ControlStatus::Closed) {
            return Err(InputError::Closed);
        }
        if !self.grants.pointer && !self.grants.keyboard {
            return Err(InputError::NotGranted);
        }
        self.locally_enabled = true;
        Ok(())
    }

    pub async fn shutdown(&mut self) -> ReleaseReport {
        self.locally_enabled = false;
        self.status = ControlStatus::Closed;
        self.release_held().await
    }

    /// Remove session/admission resources after shutdown, preserving all pending
    /// releases for a later shutdown retry. Retirement never reopens control.
    pub fn retire_for_cleanup(&mut self) -> Result<(), InputError> {
        if self.status != ControlStatus::Closed {
            return Err(InputError::Backend(
                "remote input must be closed before cleanup retirement".into(),
            ));
        }
        self.sink.retire_for_cleanup().map_err(InputError::Backend)
    }

    /// Drive from the owned session timer, independently of incoming packets.
    /// Viewers send heartbeats while actively controlling; they do not resume it.
    pub async fn tick(&mut self, now: Instant) -> Option<ReleaseReport> {
        if self.status != ControlStatus::Controlling
            || now.saturating_duration_since(self.last_activity) < INPUT_IDLE_TIMEOUT
        {
            return None;
        }
        self.status = ControlStatus::Failed;
        let report = self.release_held().await;
        if report.is_complete() {
            self.status = ControlStatus::Paused;
        }
        Some(report)
    }

    async fn release_held(&mut self) -> ReleaseReport {
        self.release_held_until(tokio::time::Instant::now() + RELEASE_BUDGET)
            .await
    }

    async fn release_held_until(&mut self, deadline: tokio::time::Instant) -> ReleaseReport {
        let mut errors = Vec::new();
        let mut exhausted = false;
        if self.sink.pending_transient() != 0 {
            match tokio::time::timeout_at(deadline, self.sink.release_transient()).await {
                Ok(Ok(())) => {}
                Ok(Err(error)) => errors.push(error),
                Err(_) => {
                    exhausted = true;
                }
            }
        }
        // Finish pointer drags before releasing modifiers that affect them.
        let buttons: Vec<_> = self.held_buttons.iter().copied().collect();
        for button in buttons {
            if exhausted || tokio::time::Instant::now() >= deadline {
                exhausted = true;
                break;
            }
            match tokio::time::timeout_at(
                deadline,
                self.sink.send(BackendInput::PointerButton {
                    button,
                    state: KeyState::Released,
                }),
            )
            .await
            {
                Ok(Ok(())) => {
                    self.held_buttons.remove(&button);
                }
                Ok(Err(error)) => errors.push(error),
                Err(_) => {
                    exhausted = true;
                    break;
                }
            }
        }
        // Release non-modifier keys first, then modifiers; never press anything.
        let mut keys: Vec<_> = self.held_keys.iter().copied().collect();
        keys.sort_by_key(|code| is_modifier(*code));
        for code in keys {
            if exhausted || tokio::time::Instant::now() >= deadline {
                exhausted = true;
                break;
            }
            match tokio::time::timeout_at(
                deadline,
                self.sink.send(BackendInput::Key {
                    code,
                    state: KeyState::Released,
                }),
            )
            .await
            {
                Ok(Ok(())) => {
                    self.held_keys.remove(&code);
                }
                Ok(Err(error)) => errors.push(error),
                Err(_) => {
                    exhausted = true;
                    break;
                }
            }
        }
        if exhausted {
            errors.push("input release deadline expired; close the platform session".into());
        }
        let report = ReleaseReport {
            errors,
            unreleased_keys: self.held_keys.len(),
            unreleased_buttons: self.held_buttons.len(),
            unreleased_transient: self.sink.pending_transient(),
        };
        self.last_release = Some(report.clone());
        report
    }
}

fn is_modifier(code: u16) -> bool {
    matches!(code, 29 | 42 | 54 | 56 | 97 | 100 | 125 | 126)
}

pub fn valid_event(event: &InputEvent) -> bool {
    match event {
        InputEvent::Key { code, .. } | InputEvent::KeyRepeat { code } => (1..=255).contains(code),
        InputEvent::Scroll { steps, .. } => *steps != 0 && (-8..=8).contains(steps),
        InputEvent::CommittedText { text } => {
            !text.is_empty()
                && text.len() <= MAX_TEXT_BYTES
                && text.chars().count() <= MAX_TEXT_SCALARS
                && !text.chars().any(char::is_control)
        }
        _ => true,
    }
}

pub fn decode_packet(bytes: &[u8]) -> Result<InputPacket, InputError> {
    if bytes.len() > MAX_INPUT_BYTES {
        return Err(InputError::InvalidEvent);
    }
    let packet: InputPacket =
        serde_json::from_slice(bytes).map_err(|_| InputError::InvalidEvent)?;
    if !valid_event(&packet.input) {
        return Err(InputError::InvalidEvent);
    }
    Ok(packet)
}

/// Sender queue. Assign sequence only when sending, after adjacent moves coalesce.
#[derive(Default)]
pub struct InputQueue {
    events: VecDeque<InputEvent>,
    sequence: u64,
    last_move: Option<Instant>,
    failed: bool,
}

impl InputQueue {
    pub fn push(&mut self, event: InputEvent) -> Result<(), InputError> {
        if self.failed {
            return Err(InputError::Closed);
        }
        if !valid_event(&event) {
            return Err(InputError::InvalidEvent);
        }
        if matches!(event, InputEvent::PointerMove { .. })
            && self
                .events
                .back()
                .is_some_and(|old| matches!(old, InputEvent::PointerMove { .. }))
        {
            *self.events.back_mut().expect("checked queue tail") = event;
            return Ok(());
        }
        if self.events.len() >= MAX_PENDING_INPUTS {
            self.events.clear();
            self.failed = true;
            return Err(InputError::QueueFull);
        }
        self.events.push_back(event);
        Ok(())
    }

    pub fn pop(&mut self, now: Instant) -> Result<Option<InputPacket>, InputError> {
        if self.failed {
            return Err(InputError::Closed);
        }
        let Some(event) = self.events.front() else {
            return Ok(None);
        };
        let movement = matches!(event, InputEvent::PointerMove { .. });
        // A following key/button boundary flushes the last position immediately.
        if movement
            && self.events.len() == 1
            && self
                .last_move
                .is_some_and(|last| now.saturating_duration_since(last) < POINTER_INTERVAL)
        {
            return Ok(None);
        }
        let Some(sequence) = self.sequence.checked_add(1) else {
            self.events.clear();
            self.failed = true;
            return Err(InputError::SequenceExhausted);
        };
        let event = self.events.pop_front().expect("checked queue head");
        self.sequence = sequence;
        if movement {
            self.last_move = Some(now);
        }
        Ok(Some(InputPacket {
            sequence,
            input: event,
        }))
    }

    /// Focus loss discards unsent motion/presses, then sends one ordered release.
    /// The caller must close the control transport if this cannot be delivered.
    pub fn pause(&mut self) -> Result<(), InputError> {
        if self.failed {
            return Err(InputError::Closed);
        }
        self.events.clear();
        self.events.push_back(InputEvent::ReleaseAll);
        Ok(())
    }

    pub fn is_empty(&self) -> bool {
        self.events.is_empty()
    }

    /// The sender must arrange this wake even when no new UI event arrives.
    pub fn next_wake(&self, now: Instant) -> Option<Instant> {
        if self.failed || self.events.is_empty() {
            return None;
        }
        if self.events.len() == 1
            && matches!(self.events.front(), Some(InputEvent::PointerMove { .. }))
        {
            return Some(
                self.last_move
                    .map_or(now, |last| (last + POINTER_INTERVAL).max(now)),
            );
        }
        Some(now)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Mutex};

    #[derive(Clone, Default)]
    struct RecordingSink {
        events: Arc<Mutex<Vec<BackendInput>>>,
        fail_once: Arc<Mutex<bool>>,
    }
    impl InputSink for RecordingSink {
        fn capabilities(&self) -> InputCapabilities {
            InputCapabilities {
                committed_text: true,
                key_repeat: true,
            }
        }
        async fn send(&mut self, event: BackendInput) -> Result<(), String> {
            self.events.lock().unwrap().push(event);
            if std::mem::take(&mut *self.fail_once.lock().unwrap()) {
                Err("uncertain OS reply".into())
            } else {
                Ok(())
            }
        }
    }
    fn binding() -> ControlBinding {
        ControlBinding {
            local_account: "local".into(),
            remote_account: "peer".into(),
            session_id: "accepted".into(),
            generation: 7,
        }
    }
    fn packet(sequence: u64, input: InputEvent) -> InputPacket {
        InputPacket { sequence, input }
    }
    fn host(sink: RecordingSink) -> InputHost<RecordingSink> {
        InputHost::new(
            binding(),
            sink,
            InputGrants {
                pointer: true,
                keyboard: true,
            },
        )
    }

    #[tokio::test]
    async fn sequence_gap_releases_held_keys_and_stops_control() {
        let sink = RecordingSink::default();
        let observed = sink.events.clone();
        let mut host = host(sink);
        host.apply(&binding(), packet(1, InputEvent::Resume))
            .await
            .unwrap();
        host.apply(
            &binding(),
            packet(
                2,
                InputEvent::Key {
                    code: 29,
                    state: KeyState::Pressed,
                },
            ),
        )
        .await
        .unwrap();
        assert_eq!(
            host.apply(
                &binding(),
                packet(
                    4,
                    InputEvent::Key {
                        code: 30,
                        state: KeyState::Pressed
                    }
                )
            )
            .await,
            Err(InputError::Sequence)
        );
        assert_eq!(host.status(), ControlStatus::Failed);
        assert_eq!(host.held_count(), (0, 0));
        assert_eq!(
            *observed.lock().unwrap(),
            vec![
                BackendInput::Key {
                    code: 29,
                    state: KeyState::Pressed
                },
                BackendInput::Key {
                    code: 29,
                    state: KeyState::Released
                },
            ]
        );
    }

    #[tokio::test]
    async fn different_session_cannot_release_current_sessions_key() {
        let sink = RecordingSink::default();
        let observed = sink.events.clone();
        let mut host = host(sink);
        host.apply(&binding(), packet(1, InputEvent::Resume))
            .await
            .unwrap();
        host.apply(
            &binding(),
            packet(
                2,
                InputEvent::Key {
                    code: 30,
                    state: KeyState::Pressed,
                },
            ),
        )
        .await
        .unwrap();
        let mut stale = binding();
        stale.generation -= 1;
        assert_eq!(
            host.apply(&stale, packet(3, InputEvent::ReleaseAll)).await,
            Err(InputError::WrongSession)
        );
        assert_eq!(host.held_count(), (1, 0));
        assert_eq!(observed.lock().unwrap().len(), 1);
        assert!(host.shutdown().await.is_complete());
    }

    #[tokio::test]
    async fn pause_requires_explicit_resume_and_host_pause_cannot_be_overridden() {
        let sink = RecordingSink::default();
        let observed = sink.events.clone();
        let mut host = host(sink);
        host.apply(&binding(), packet(1, InputEvent::Resume))
            .await
            .unwrap();
        host.apply(&binding(), packet(2, InputEvent::ReleaseAll))
            .await
            .unwrap();
        host.apply(
            &binding(),
            packet(3, InputEvent::PointerMove { x: 1, y: 2 }),
        )
        .await
        .unwrap();
        assert!(observed.lock().unwrap().is_empty());
        host.apply(&binding(), packet(4, InputEvent::Resume))
            .await
            .unwrap();
        host.apply(
            &binding(),
            packet(5, InputEvent::PointerMove { x: 1, y: 2 }),
        )
        .await
        .unwrap();
        assert_eq!(observed.lock().unwrap().len(), 1);
        assert!(host.pause_locally().await.is_complete());
        assert_eq!(
            host.apply(&binding(), packet(6, InputEvent::Resume)).await,
            Err(InputError::NotGranted)
        );
    }

    #[tokio::test]
    async fn uncertain_key_down_is_followed_by_release() {
        let sink = RecordingSink::default();
        *sink.fail_once.lock().unwrap() = true;
        let observed = sink.events.clone();
        let mut host = host(sink);
        host.apply(&binding(), packet(1, InputEvent::Resume))
            .await
            .unwrap();
        assert!(matches!(
            host.apply(
                &binding(),
                packet(
                    2,
                    InputEvent::Key {
                        code: 30,
                        state: KeyState::Pressed
                    }
                )
            )
            .await,
            Err(InputError::Backend(_))
        ));
        assert_eq!(host.held_count(), (0, 0));
        assert_eq!(observed.lock().unwrap().len(), 2);
        assert_eq!(
            observed.lock().unwrap()[1],
            BackendInput::Key {
                code: 30,
                state: KeyState::Released
            }
        );
    }

    #[test]
    fn motion_coalescing_preserves_click_position_and_boundaries() {
        let mut queue = InputQueue::default();
        queue
            .push(InputEvent::PointerMove { x: 10, y: 10 })
            .unwrap();
        queue
            .push(InputEvent::PointerMove { x: 20, y: 20 })
            .unwrap();
        queue
            .push(InputEvent::PointerButton {
                button: PointerButton::Left,
                state: KeyState::Pressed,
            })
            .unwrap();
        queue
            .push(InputEvent::PointerMove { x: 30, y: 30 })
            .unwrap();
        queue
            .push(InputEvent::PointerButton {
                button: PointerButton::Left,
                state: KeyState::Released,
            })
            .unwrap();
        let now = Instant::now();
        let mut sent = Vec::new();
        while let Some(packet) = queue.pop(now).unwrap() {
            sent.push(packet);
        }
        assert_eq!(sent.len(), 4);
        assert_eq!(
            sent.iter().map(|p| p.sequence).collect::<Vec<_>>(),
            vec![1, 2, 3, 4]
        );
        assert_eq!(sent[0].input, InputEvent::PointerMove { x: 20, y: 20 });
        assert_eq!(sent[2].input, InputEvent::PointerMove { x: 30, y: 30 });
    }

    #[test]
    fn overflow_stops_sender_instead_of_dropping_a_release_boundary() {
        let mut queue = InputQueue::default();
        for _ in 0..MAX_PENDING_INPUTS {
            queue.push(InputEvent::Resume).unwrap();
        }
        assert_eq!(
            queue.push(InputEvent::ReleaseAll),
            Err(InputError::QueueFull)
        );
        assert_eq!(queue.pop(Instant::now()), Err(InputError::Closed));
    }

    #[test]
    fn pause_discards_unsent_presses_without_creating_sequence_gap() {
        let mut queue = InputQueue::default();
        queue.push(InputEvent::Resume).unwrap();
        assert_eq!(queue.pop(Instant::now()).unwrap().unwrap().sequence, 1);
        queue
            .push(InputEvent::Key {
                code: 30,
                state: KeyState::Pressed,
            })
            .unwrap();
        queue.pause().unwrap();
        assert_eq!(
            queue.pop(Instant::now()).unwrap(),
            Some(packet(2, InputEvent::ReleaseAll))
        );
    }

    #[test]
    fn malformed_input_is_rejected_without_decoding_arbitrary_fields() {
        assert_eq!(
            decode_packet(br#"{"sequence":1,"input":{"type":"key","code":0,"state":"pressed"}}"#),
            Err(InputError::InvalidEvent)
        );
        assert_eq!(
            decode_packet(
                br#"{"sequence":1,"input":{"type":"scroll","axis":"vertical","steps":9}}"#
            ),
            Err(InputError::InvalidEvent)
        );
        assert_eq!(
            decode_packet(br#"{"sequence":1,"input":{"type":"resume"},"target":"other"}"#),
            Err(InputError::InvalidEvent)
        );
        assert_eq!(
            decode_packet(&vec![b' '; MAX_INPUT_BYTES + 1]),
            Err(InputError::InvalidEvent)
        );
    }

    struct PendingDownSink;
    impl InputSink for PendingDownSink {
        async fn send(&mut self, event: BackendInput) -> Result<(), String> {
            if matches!(
                event,
                BackendInput::Key {
                    state: KeyState::Pressed,
                    ..
                }
            ) {
                std::future::pending::<()>().await;
            }
            Ok(())
        }
    }

    #[tokio::test]
    async fn cancelling_a_down_does_not_admit_another_input() {
        let mut host = InputHost::new(
            binding(),
            PendingDownSink,
            InputGrants {
                pointer: true,
                keyboard: true,
            },
        );
        let authenticated = binding();
        host.apply(&authenticated, packet(1, InputEvent::Resume))
            .await
            .unwrap();
        let mut pending = Box::pin(host.apply(
            &authenticated,
            packet(
                2,
                InputEvent::Key {
                    code: 30,
                    state: KeyState::Pressed,
                },
            ),
        ));
        std::future::poll_fn(|context| {
            assert!(pending.as_mut().poll(context).is_pending());
            std::task::Poll::Ready(())
        })
        .await;
        drop(pending);
        assert_eq!(host.status(), ControlStatus::Failed);
        assert_eq!(host.held_count(), (1, 0));
        assert_eq!(
            host.apply(&authenticated, packet(3, InputEvent::Resume))
                .await,
            Err(InputError::Closed)
        );
        assert!(host.shutdown().await.is_complete());
    }

    struct PendingReleaseSink {
        attempts: Arc<std::sync::atomic::AtomicUsize>,
    }
    impl InputSink for PendingReleaseSink {
        async fn send(&mut self, event: BackendInput) -> Result<(), String> {
            if matches!(
                event,
                BackendInput::Key {
                    state: KeyState::Released,
                    ..
                }
            ) {
                self.attempts
                    .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                std::future::pending::<()>().await;
            }
            Ok(())
        }
    }

    #[tokio::test]
    async fn one_stalled_release_exhausts_shared_budget_without_serial_retries() {
        let attempts = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let mut host = InputHost::new(
            binding(),
            PendingReleaseSink {
                attempts: attempts.clone(),
            },
            InputGrants {
                pointer: true,
                keyboard: true,
            },
        );
        host.apply(&binding(), packet(1, InputEvent::Resume))
            .await
            .unwrap();
        for (sequence, code) in [(2, 29), (3, 30)] {
            host.apply(
                &binding(),
                packet(
                    sequence,
                    InputEvent::Key {
                        code,
                        state: KeyState::Pressed,
                    },
                ),
            )
            .await
            .unwrap();
        }
        let report = host
            .release_held_until(tokio::time::Instant::now() + Duration::from_millis(1))
            .await;
        assert!(attempts.load(std::sync::atomic::Ordering::SeqCst) <= 1);
        assert_eq!(report.unreleased_keys, 2);
        assert!(!report.is_complete());
    }

    #[tokio::test]
    async fn local_pause_does_not_reopen_a_closed_host() {
        let mut host = host(RecordingSink::default());
        assert!(host.shutdown().await.is_complete());
        assert!(host.pause_locally().await.is_complete());
        assert_eq!(host.status(), ControlStatus::Closed);
        assert_eq!(host.enable_locally(), Err(InputError::Closed));
    }

    #[test]
    fn trailing_move_has_a_timer_wake_without_another_input_event() {
        let now = Instant::now();
        let mut queue = InputQueue::default();
        queue.push(InputEvent::PointerMove { x: 1, y: 1 }).unwrap();
        assert!(queue.pop(now).unwrap().is_some());
        queue.push(InputEvent::PointerMove { x: 2, y: 2 }).unwrap();
        assert_eq!(queue.pop(now).unwrap(), None);
        assert_eq!(queue.next_wake(now), Some(now + POINTER_INTERVAL));
        assert_eq!(
            queue.pop(now + POINTER_INTERVAL).unwrap(),
            Some(packet(2, InputEvent::PointerMove { x: 2, y: 2 }))
        );
    }

    #[tokio::test]
    async fn committed_unicode_and_explicit_repeat_preserve_their_distinct_meaning() {
        let sink = RecordingSink::default();
        let observed = sink.events.clone();
        let mut host = host(sink);
        host.apply(&binding(), packet(1, InputEvent::Resume))
            .await
            .unwrap();
        host.apply(
            &binding(),
            packet(
                2,
                InputEvent::CommittedText {
                    text: "\u{65e5}\u{672c}".into(),
                },
            ),
        )
        .await
        .unwrap();
        host.apply(
            &binding(),
            packet(
                3,
                InputEvent::Key {
                    code: 30,
                    state: KeyState::Pressed,
                },
            ),
        )
        .await
        .unwrap();
        host.apply(&binding(), packet(4, InputEvent::KeyRepeat { code: 30 }))
            .await
            .unwrap();
        assert_eq!(
            *observed.lock().unwrap(),
            vec![
                BackendInput::CommittedText {
                    text: "\u{65e5}\u{672c}".into()
                },
                BackendInput::Key {
                    code: 30,
                    state: KeyState::Pressed
                },
                BackendInput::KeyRepeat { code: 30 },
            ]
        );
        assert_eq!(host.held_count(), (1, 0));
        assert!(host.shutdown().await.is_complete());
    }

    #[tokio::test]
    async fn text_does_not_accidentally_apply_a_held_control_shortcut() {
        let sink = RecordingSink::default();
        let observed = sink.events.clone();
        let mut host = host(sink);
        host.apply(&binding(), packet(1, InputEvent::Resume))
            .await
            .unwrap();
        host.apply(
            &binding(),
            packet(
                2,
                InputEvent::Key {
                    code: 29,
                    state: KeyState::Pressed,
                },
            ),
        )
        .await
        .unwrap();
        assert_eq!(
            host.apply(
                &binding(),
                packet(3, InputEvent::CommittedText { text: "a".into() })
            )
            .await,
            Err(InputError::KeysHeld)
        );
        assert_eq!(observed.lock().unwrap().len(), 2);
        assert_eq!(
            observed.lock().unwrap()[1],
            BackendInput::Key {
                code: 29,
                state: KeyState::Released
            }
        );
        assert!(host.cleanup_report().unwrap().is_complete());
    }

    struct FailReleaseSink;
    impl InputSink for FailReleaseSink {
        async fn send(&mut self, event: BackendInput) -> Result<(), String> {
            if matches!(
                event,
                BackendInput::Key {
                    state: KeyState::Released,
                    ..
                }
            ) {
                Err("portal release reply missing".into())
            } else {
                Ok(())
            }
        }
    }

    #[tokio::test]
    async fn sequence_failure_keeps_cleanup_failure_for_the_close_ui() {
        let mut host = InputHost::new(
            binding(),
            FailReleaseSink,
            InputGrants {
                pointer: true,
                keyboard: true,
            },
        );
        host.apply(&binding(), packet(1, InputEvent::Resume))
            .await
            .unwrap();
        host.apply(
            &binding(),
            packet(
                2,
                InputEvent::Key {
                    code: 30,
                    state: KeyState::Pressed,
                },
            ),
        )
        .await
        .unwrap();
        assert_eq!(
            host.apply(&binding(), packet(4, InputEvent::Heartbeat))
                .await,
            Err(InputError::Sequence)
        );
        let report = host.cleanup_report().unwrap();
        assert_eq!(report.unreleased_keys, 1);
        assert_eq!(report.errors, vec!["portal release reply missing"]);
        assert!(!report.is_complete());
    }

    #[tokio::test]
    async fn stalled_input_releases_keys_and_heartbeat_does_not_resume_it() {
        let mut host = host(RecordingSink::default());
        host.apply(&binding(), packet(1, InputEvent::Resume))
            .await
            .unwrap();
        host.apply(
            &binding(),
            packet(
                2,
                InputEvent::Key {
                    code: 30,
                    state: KeyState::Pressed,
                },
            ),
        )
        .await
        .unwrap();
        let due = host.last_activity + INPUT_IDLE_TIMEOUT;
        assert!(host.tick(due).await.unwrap().is_complete());
        assert_eq!(host.status(), ControlStatus::Paused);
        assert_eq!(host.held_count(), (0, 0));
        host.apply(&binding(), packet(3, InputEvent::Heartbeat))
            .await
            .unwrap();
        assert_eq!(host.status(), ControlStatus::Paused);
    }

    struct PendingUnicodeSink {
        pending_symbol: bool,
        release_fails: bool,
    }
    impl InputSink for PendingUnicodeSink {
        fn capabilities(&self) -> InputCapabilities {
            InputCapabilities {
                committed_text: true,
                key_repeat: false,
            }
        }
        fn pending_transient(&self) -> usize {
            usize::from(self.pending_symbol)
        }
        async fn release_transient(&mut self) -> Result<(), String> {
            if self.release_fails {
                Err("Unicode release reply missing".into())
            } else {
                self.pending_symbol = false;
                Ok(())
            }
        }
        async fn send(&mut self, event: BackendInput) -> Result<(), String> {
            if matches!(event, BackendInput::CommittedText { .. }) {
                self.pending_symbol = true;
                std::future::pending::<()>().await;
            }
            Ok(())
        }
    }

    #[tokio::test]
    async fn cancelled_unicode_keeps_its_symbol_until_confirmed_cleanup() {
        for release_fails in [false, true] {
            let sink = PendingUnicodeSink {
                pending_symbol: false,
                release_fails,
            };
            let mut host = InputHost::new(
                binding(),
                sink,
                InputGrants {
                    pointer: true,
                    keyboard: true,
                },
            );
            let authenticated = binding();
            host.apply(&authenticated, packet(1, InputEvent::Resume))
                .await
                .unwrap();
            let mut pending = Box::pin(host.apply(
                &authenticated,
                packet(
                    2,
                    InputEvent::CommittedText {
                        text: "\u{20ac}".into(),
                    },
                ),
            ));
            std::future::poll_fn(|context| {
                assert!(pending.as_mut().poll(context).is_pending());
                std::task::Poll::Ready(())
            })
            .await;
            drop(pending);
            assert_eq!(host.status(), ControlStatus::Failed);
            assert_eq!(host.sink.pending_transient(), 1);
            let report = host.shutdown().await;
            assert_eq!(report.is_complete(), !release_fails);
            assert_eq!(report.unreleased_transient, usize::from(release_fails));
            assert_eq!(host.cleanup_report(), Some(&report));
        }
    }

    struct RetiringSink {
        guard: Option<Arc<()>>,
        retire_calls: Arc<Mutex<usize>>,
        events: Arc<Mutex<Vec<BackendInput>>>,
        fail_release_once: bool,
    }
    impl InputSink for RetiringSink {
        fn retire_for_cleanup(&mut self) -> Result<(), String> {
            *self.retire_calls.lock().unwrap() += 1;
            self.guard = None;
            Ok(())
        }
        async fn send(&mut self, event: BackendInput) -> Result<(), String> {
            let release = matches!(
                event,
                BackendInput::Key {
                    state: KeyState::Released,
                    ..
                }
            );
            if !release && self.guard.is_none() {
                return Err("capture admission has retired".into());
            }
            self.events.lock().unwrap().push(event);
            if release && std::mem::take(&mut self.fail_release_once) {
                Err("key release reply missing".into())
            } else {
                Ok(())
            }
        }
    }

    #[tokio::test]
    async fn cleanup_retirement_refuses_open_control_without_calling_sink() {
        let guard = Arc::new(());
        let observed_guard = Arc::downgrade(&guard);
        let retire_calls = Arc::new(Mutex::new(0));
        let sink = RetiringSink {
            guard: Some(guard),
            retire_calls: retire_calls.clone(),
            events: Arc::new(Mutex::new(Vec::new())),
            fail_release_once: false,
        };
        let mut host = InputHost::new(
            binding(),
            sink,
            InputGrants {
                pointer: true,
                keyboard: true,
            },
        );
        assert!(matches!(
            host.retire_for_cleanup(),
            Err(InputError::Backend(_))
        ));
        assert_eq!(host.status(), ControlStatus::Paused);
        host.apply(&binding(), packet(1, InputEvent::Resume))
            .await
            .unwrap();
        assert!(matches!(
            host.retire_for_cleanup(),
            Err(InputError::Backend(_))
        ));
        assert_eq!(host.status(), ControlStatus::Controlling);
        assert_eq!(*retire_calls.lock().unwrap(), 0);
        assert!(observed_guard.upgrade().is_some());
        host.apply(
            &binding(),
            packet(
                2,
                InputEvent::Key {
                    code: 30,
                    state: KeyState::Pressed,
                },
            ),
        )
        .await
        .unwrap();
        assert_eq!(host.held_count(), (1, 0));
        assert!(host.shutdown().await.is_complete());
    }

    #[tokio::test]
    async fn closed_retirement_drops_guard_but_preserves_failed_key_release_retry() {
        let guard = Arc::new(());
        let observed_guard = Arc::downgrade(&guard);
        let retire_calls = Arc::new(Mutex::new(0));
        let events = Arc::new(Mutex::new(Vec::new()));
        let sink = RetiringSink {
            guard: Some(guard),
            retire_calls: retire_calls.clone(),
            events: events.clone(),
            fail_release_once: true,
        };
        let mut host = InputHost::new(
            binding(),
            sink,
            InputGrants {
                pointer: true,
                keyboard: true,
            },
        );
        host.apply(&binding(), packet(1, InputEvent::Resume))
            .await
            .unwrap();
        host.apply(
            &binding(),
            packet(
                2,
                InputEvent::Key {
                    code: 30,
                    state: KeyState::Pressed,
                },
            ),
        )
        .await
        .unwrap();
        let failed = host.shutdown().await;
        assert_eq!(failed.unreleased_keys, 1);
        assert_eq!(failed.errors, vec!["key release reply missing"]);
        assert_eq!(host.status(), ControlStatus::Closed);
        host.retire_for_cleanup().unwrap();
        assert_eq!(*retire_calls.lock().unwrap(), 1);
        assert!(observed_guard.upgrade().is_none());
        assert_eq!(host.held_count(), (1, 0));
        assert_eq!(host.cleanup_report(), Some(&failed));
        assert_eq!(host.enable_locally(), Err(InputError::Closed));
        assert_eq!(
            host.apply(&binding(), packet(3, InputEvent::Resume)).await,
            Err(InputError::Closed)
        );
        assert!(host.shutdown().await.is_complete());
        assert_eq!(host.status(), ControlStatus::Closed);
        assert_eq!(host.held_count(), (0, 0));
        assert_eq!(
            *events.lock().unwrap(),
            vec![
                BackendInput::Key {
                    code: 30,
                    state: KeyState::Pressed
                },
                BackendInput::Key {
                    code: 30,
                    state: KeyState::Released
                },
                BackendInput::Key {
                    code: 30,
                    state: KeyState::Released
                },
            ]
        );
    }
}
