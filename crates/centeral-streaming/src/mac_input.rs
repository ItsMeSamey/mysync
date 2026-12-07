#![forbid(unsafe_code)]

//! Input for an explicitly granted host-selected macOS window or display.
//! Window input is process-scoped and requires exact-window focus. Display input
//! is global: its keyboard events reach the application's current focused window.

use super::input::{
    BackendInput, ControlBinding, InputCapabilities, InputSink, KeyState, PointerButton, ScrollAxis,
};
use crate::mac_capture::{CaptureBinding, MacCapture, SourceIdentity};
use core_graphics::display::CGDisplay;
use core_graphics::event::{
    CGEvent, CGEventFlags, CGEventTapLocation, CGEventType, CGMouseButton, EventField,
    ScrollEventUnit,
};
use core_graphics::event_source::{CGEventSource, CGEventSourceStateID};
use core_graphics::geometry::CGPoint;
use std::collections::{BTreeMap, BTreeSet};
use std::future::{Future, ready};

pub const DELIVERY_SCOPE: &str =
    "Input is sent to the selected window's application while that window has focus.";
pub const DISPLAY_DELIVERY_SCOPE: &str =
    "Control the selected display. Keyboard input goes to the Mac's currently focused application.";

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct LogicalRect {
    pub x: f64,
    pub y: f64,
    pub width: f64,
    pub height: f64,
}

impl LogicalRect {
    pub fn validate(self) -> Result<Self, String> {
        if [self.x, self.y, self.width, self.height]
            .into_iter()
            .any(|value| !value.is_finite() || value.abs() > 1_000_000.0)
            || self.width <= 0.0
            || self.height <= 0.0
        {
            return Err("The selected window has invalid screen coordinates.".into());
        }
        Ok(self)
    }

    fn point(self, normalized: (u16, u16)) -> CGPoint {
        // Native global display points, not encoded-video or Retina pixels.
        CGPoint::new(
            self.x + f64::from(normalized.0) / f64::from(u16::MAX) * (self.width - 1.0).max(0.0),
            self.y + f64::from(normalized.1) / f64::from(u16::MAX) * (self.height - 1.0).max(0.0),
        )
    }
}

/// Constructed from the host's actual selected source, never deserialized from
/// a remote packet. The guard must also compare the retained process instance.
#[derive(Clone, Debug)]
pub struct HostSelectedWindow {
    binding: ControlBinding,
    process_id: i32,
    window_id: u32,
    source_instance: String,
}

impl HostSelectedWindow {
    pub fn from_host_selection(
        binding: ControlBinding,
        process_id: i32,
        window_id: u32,
        source_instance: String,
    ) -> Result<Self, String> {
        if process_id <= 0
            || window_id == 0
            || source_instance.is_empty()
            || source_instance.len() > 256
            || binding.local_account.is_empty()
            || binding.remote_account.is_empty()
            || binding.session_id.is_empty()
        {
            return Err("The selected window identity is incomplete.".into());
        }
        Ok(Self {
            binding,
            process_id,
            window_id,
            source_instance,
        })
    }

    pub fn binding(&self) -> &ControlBinding {
        &self.binding
    }
    pub fn process_id(&self) -> i32 {
        self.process_id
    }
    pub fn window_id(&self) -> u32 {
        self.window_id
    }
    pub fn source_instance(&self) -> &str {
        &self.source_instance
    }
}

#[derive(Clone, Copy, Debug)]
pub struct WindowObservation {
    /// The retained process instance still matches, even if its window closed.
    /// A matching PID alone is insufficient because the OS can reuse PIDs.
    pub process_instance_matches: bool,
    /// The exact selected window still belongs to the retained process instance.
    pub window_matches: bool,
    /// True only for the exact selected window, not merely its application.
    pub focused: bool,
    /// Fresh global display-point bounds, absent when the selected window closed.
    pub bounds: Option<LogicalRect>,
}

/// This callback is supplied by the local capture owner. It must make a bounded
/// native observation; a cached route or peer-provided identity is insufficient.
pub type WindowGuard =
    Box<dyn FnMut(&HostSelectedWindow) -> Result<WindowObservation, String> + Send>;

/// Construct only from the actual local display selection and session grant.
/// Neither the selected display nor its native identity comes from input packets.
#[derive(Clone, Debug)]
pub struct HostSelectedDisplay {
    binding: ControlBinding,
    display_id: u32,
    source_instance: String,
}

impl HostSelectedDisplay {
    pub fn from_host_selection(
        binding: ControlBinding,
        display_id: u32,
        source_instance: String,
    ) -> Result<Self, String> {
        if display_id == 0
            || source_instance.is_empty()
            || source_instance.len() > 256
            || binding.local_account.is_empty()
            || binding.remote_account.is_empty()
            || binding.session_id.is_empty()
        {
            return Err("The selected display identity is incomplete.".into());
        }
        Ok(Self {
            binding,
            display_id,
            source_instance,
        })
    }

    pub fn binding(&self) -> &ControlBinding {
        &self.binding
    }
    pub fn display_id(&self) -> u32 {
        self.display_id
    }
    pub fn source_instance(&self) -> &str {
        &self.source_instance
    }
}

#[derive(Clone, Copy, Debug)]
pub struct DisplayObservation {
    /// Actual retained display identity, not just a stale numeric display ID.
    pub display_instance_matches: bool,
    /// Fresh global display-point bounds, absent after display removal.
    pub bounds: Option<LogicalRect>,
}

/// Bounded current native observation supplied by the local capture owner.
pub type DisplayGuard =
    Box<dyn FnMut(&HostSelectedDisplay) -> Result<DisplayObservation, String> + Send>;

enum NativeTarget {
    Window {
        target: HostSelectedWindow,
        guard: WindowGuard,
    },
    Display {
        target: HostSelectedDisplay,
        guard: DisplayGuard,
    },
    RetiredDisplay,
    RetiredWindow,
}

/// Process-scoped input for a locally selected, focused window.
pub struct MacInputSink {
    inner: MacInputCore,
}

impl MacInputSink {
    /// Requires an explicit local grant for this exact account/session binding.
    pub fn new(target: HostSelectedWindow, guard: WindowGuard) -> Result<Self, String> {
        let inner = MacInputCore::new(NativeTarget::Window { target, guard })?;
        Ok(Self { inner })
    }

    pub fn target(&self) -> Option<&HostSelectedWindow> {
        match &self.inner.target {
            NativeTarget::Window { target, .. } => Some(target),
            _ => None,
        }
    }
    pub fn pause(&mut self) -> MacReleaseReport {
        self.inner.pause()
    }
    pub fn resume_after_local_consent(&mut self) -> Result<(), String> {
        self.inner.resume_after_local_consent()
    }
    pub fn release_all(&mut self) -> MacReleaseReport {
        self.inner.release_all()
    }
}

/// Global keyboard/mouse delivery for an explicitly consented selected display.
/// The UI must show DISPLAY_DELIVERY_SCOPE and a reachable Stop control. Pointer
/// coordinates stay in the selected display; keyboard focus remains macOS-owned.
pub struct MacDisplayInputSink {
    inner: MacInputCore,
}

impl MacDisplayInputSink {
    /// Call only after a separate local approval of DISPLAY_DELIVERY_SCOPE.
    /// The native source comes from this active capture, never a viewer packet.
    pub fn for_capture(
        capture: &MacCapture,
        expected_capture: &CaptureBinding,
        binding: ControlBinding,
    ) -> Result<Self, String> {
        let source = capture.source();
        if source.binding() != expected_capture
            || source.binding().account_id != binding.local_account
            || !capture.is_active()
        {
            return Err("The macOS capture is not active for this control session.".into());
        }
        let SourceIdentity::Display { display_id } = source.identity() else {
            return Err(
                "Select a display for keyboard and mouse control; window sharing is view-only."
                    .into(),
            );
        };
        let display_id = *display_id;
        let expected = NativeDisplaySnapshot::observe(display_id)?;
        let rect = source.rect();
        let selected = LogicalRect {
            x: rect.x,
            y: rect.y,
            width: rect.width,
            height: rect.height,
        };
        if expected.bounds != selected {
            return Err(
                "The selected display geometry changed before control was approved.".into(),
            );
        }
        let instance = format!(
            "{}:{}:{}:{}:{}",
            display_id, expected.vendor, expected.model, expected.serial, expected.unit
        );
        let target = HostSelectedDisplay::from_host_selection(binding, display_id, instance)?;
        let expected_target = target.clone();
        let frames = capture.frames();
        let mut revoked = false;
        let guard: DisplayGuard = Box::new(move |actual| {
            if actual.binding() != expected_target.binding()
                || actual.display_id() != expected_target.display_id()
                || actual.source_instance() != expected_target.source_instance()
            {
                revoked = true;
            }
            if !frames.is_open() {
                revoked = true;
            }
            let current = NativeDisplaySnapshot::observe(display_id).ok();
            if current.as_ref() != Some(&expected) {
                revoked = true;
            }
            Ok(DisplayObservation {
                display_instance_matches: !revoked,
                bounds: (!revoked).then_some(expected.bounds),
            })
        });
        Self::new(target, guard)
    }

    /// Requires an explicit local display-control grant, not just capture consent.
    pub fn new(target: HostSelectedDisplay, guard: DisplayGuard) -> Result<Self, String> {
        let inner = MacInputCore::new(NativeTarget::Display { target, guard })?;
        Ok(Self { inner })
    }

    pub fn target(&self) -> Option<&HostSelectedDisplay> {
        match &self.inner.target {
            NativeTarget::Display { target, .. } => Some(target),
            _ => None,
        }
    }
    pub fn pause(&mut self) -> MacReleaseReport {
        self.inner.pause()
    }
    pub fn resume_after_local_consent(&mut self) -> Result<(), String> {
        self.inner.resume_after_local_consent()
    }
    pub fn release_all(&mut self) -> MacReleaseReport {
        self.inner.release_all()
    }
}

#[derive(Clone, Debug, PartialEq)]
struct NativeDisplaySnapshot {
    bounds: LogicalRect,
    vendor: u32,
    model: u32,
    serial: u32,
    unit: u32,
    pixels: (u64, u64),
    rotation: f64,
}

impl NativeDisplaySnapshot {
    fn observe(id: u32) -> Result<Self, String> {
        let display = CGDisplay::new(id);
        if !display.is_online() || !display.is_active() || display.is_asleep() {
            return Err("The selected display is no longer active.".into());
        }
        let rect = display.bounds();
        let bounds = LogicalRect {
            x: rect.origin.x,
            y: rect.origin.y,
            width: rect.size.width,
            height: rect.size.height,
        }
        .validate()?;
        let rotation = display.rotation();
        let pixels = (display.pixels_wide(), display.pixels_high());
        if !rotation.is_finite() || pixels.0 == 0 || pixels.1 == 0 {
            return Err("The selected display has invalid pixel geometry.".into());
        }
        Ok(Self {
            bounds,
            vendor: display.vendor_number(),
            model: display.model_number(),
            serial: display.serial_number(),
            unit: display.unit_number(),
            pixels,
            rotation,
        })
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct MacReleaseReport {
    /// These counts describe submitted native events, not application receipt.
    pub posted_keys: usize,
    pub posted_buttons: usize,
    pub remaining_keys: usize,
    pub remaining_buttons: usize,
    pub errors: Vec<String>,
}

/// No queue or worker is hidden here. The common InputHost owns ordered dispatch
/// and the account/session-generation checks.
struct MacInputCore {
    target: NativeTarget,
    enabled: bool,
    position: (u16, u16),
    last_bounds: Option<LogicalRect>,
    held_keys: BTreeSet<u16>,
    held_buttons: BTreeMap<PointerButton, i64>,
    next_button_number: i64,
}

impl MacInputCore {
    /// Call only after the local host explicitly grants this session control.
    /// The permission check never prompts or changes system settings.
    fn new(target: NativeTarget) -> Result<Self, String> {
        let mut sink = Self {
            target,
            enabled: true,
            position: (u16::MAX / 2, u16::MAX / 2),
            last_bounds: None,
            held_keys: BTreeSet::new(),
            held_buttons: BTreeMap::new(),
            next_button_number: 1,
        };
        sink.observe(false)?;
        Ok(sink)
    }

    pub fn pause(&mut self) -> MacReleaseReport {
        self.enabled = false;
        self.release_all()
    }

    /// Local explicit consent is required again; remote focus gain is not enough.
    pub fn resume_after_local_consent(&mut self) -> Result<(), String> {
        if self.is_retired() {
            return Err("This control session has retired and can only release held input.".into());
        }
        self.observe(false)?;
        self.enabled = true;
        Ok(())
    }

    pub fn release_all(&mut self) -> MacReleaseReport {
        let mut report = MacReleaseReport::default();
        let buttons: Vec<_> = self.held_buttons.keys().copied().collect();
        for button in buttons {
            match self.dispatch(BackendInput::PointerButton {
                button,
                state: KeyState::Released,
            }) {
                Ok(()) => report.posted_buttons += 1,
                Err(error) => report.errors.push(error),
            }
        }
        let mut keys: Vec<_> = self.held_keys.iter().copied().collect();
        keys.sort_by_key(|code| is_modifier(*code));
        for code in keys {
            match self.dispatch(BackendInput::Key {
                code,
                state: KeyState::Released,
            }) {
                Ok(()) => report.posted_keys += 1,
                Err(error) => report.errors.push(error),
            }
        }
        report.remaining_keys = self.held_keys.len();
        report.remaining_buttons = self.held_buttons.len();
        report
    }

    fn is_retired(&self) -> bool {
        matches!(
            self.target,
            NativeTarget::RetiredDisplay | NativeTarget::RetiredWindow
        )
    }

    /// Strip account identity and captured admission closures without OS calls.
    /// Only a closed InputHost can transfer this sink into the cleanup registry.
    fn retire_for_cleanup(&mut self) -> Result<(), String> {
        self.enabled = false;
        let previous = std::mem::replace(&mut self.target, NativeTarget::RetiredWindow);
        self.target = match previous {
            NativeTarget::Display { .. } | NativeTarget::RetiredDisplay => {
                NativeTarget::RetiredDisplay
            }
            NativeTarget::Window { .. } | NativeTarget::RetiredWindow => {
                NativeTarget::RetiredWindow
            }
        };
        if matches!(self.target, NativeTarget::RetiredWindow)
            && (!self.held_keys.is_empty() || !self.held_buttons.is_empty())
        {
            return Err("Window input cleanup cannot verify the retired process instance.".into());
        }
        Ok(())
    }

    fn source_bounds(&mut self, release: bool) -> Result<LogicalRect, String> {
        match &mut self.target {
            NativeTarget::Window { target, guard } => {
                resolve_observation(guard(target)?, release, self.last_bounds)
            }
            NativeTarget::Display { target, guard } => {
                resolve_display_observation(guard(target)?, release, self.last_bounds)
            }
            NativeTarget::RetiredDisplay if release => self
                .last_bounds
                .ok_or_else(|| "No validated coordinates remain for held-input release.".into()),
            NativeTarget::RetiredDisplay => Err("This control session has retired.".into()),
            NativeTarget::RetiredWindow => {
                Err("Window input cleanup cannot verify the retired process instance.".into())
            }
        }
    }

    fn observe(&mut self, release: bool) -> Result<LogicalRect, String> {
        let bounds = self.source_bounds(release)?;
        if !macos_accessibility_client::accessibility::application_is_trusted() {
            return Err("macOS Accessibility permission is required for remote control.".into());
        }
        self.last_bounds = Some(bounds);
        Ok(bounds)
    }

    fn event_source() -> Result<CGEventSource, String> {
        CGEventSource::new(CGEventSourceStateID::Private)
            .map_err(|()| "macOS could not create an input event source.".into())
    }

    fn flags_with(&self, changed: Option<(u16, bool)>) -> CGEventFlags {
        modifier_flags(&self.held_keys, changed)
    }

    fn post(&self, event: CGEvent) -> Result<(), String> {
        // Core Graphics exposes no consumption result. Only the locally granted
        // display mode uses global events; no focus-forcing API is called here.
        match &self.target {
            NativeTarget::Window { target, .. } => event.post_to_pid(target.process_id),
            NativeTarget::Display { .. } | NativeTarget::RetiredDisplay => {
                event.post(CGEventTapLocation::HID)
            }
            NativeTarget::RetiredWindow => {
                return Err("The retired window input target is unavailable.".into());
            }
        }
        Ok(())
    }

    fn dispatch(&mut self, input: BackendInput) -> Result<(), String> {
        let release = matches!(
            input,
            BackendInput::Key {
                state: KeyState::Released,
                ..
            } | BackendInput::PointerButton {
                state: KeyState::Released,
                ..
            }
        );
        if !release && (!self.enabled || self.is_retired()) {
            return Err("Remote control is paused.".into());
        }
        // Unknown ups are harmless and must never be sent to another native key.
        match input {
            BackendInput::Key {
                code,
                state: KeyState::Released,
            } if !self.held_keys.contains(&code) => return Ok(()),
            BackendInput::PointerButton {
                button,
                state: KeyState::Released,
            } if !self.held_buttons.contains_key(&button) => return Ok(()),
            _ => {}
        }
        let bounds = self.observe(release)?;
        match input {
            BackendInput::PointerMove { x, y } => {
                let point = bounds.point((x, y));
                let (kind, button) = if self.held_buttons.contains_key(&PointerButton::Left) {
                    (CGEventType::LeftMouseDragged, CGMouseButton::Left)
                } else if self.held_buttons.contains_key(&PointerButton::Right) {
                    (CGEventType::RightMouseDragged, CGMouseButton::Right)
                } else if self.held_buttons.contains_key(&PointerButton::Middle) {
                    (CGEventType::OtherMouseDragged, CGMouseButton::Center)
                } else {
                    (CGEventType::MouseMoved, CGMouseButton::Left)
                };
                let event = CGEvent::new_mouse_event(Self::event_source()?, kind, point, button)
                    .map_err(|()| "macOS could not create a pointer event.".to_string())?;
                event.set_flags(self.flags_with(None));
                self.post(event)?;
                self.position = (x, y);
            }
            BackendInput::PointerButton { button, state } => {
                let down = state == KeyState::Pressed;
                if down && self.held_buttons.contains_key(&button) {
                    return Ok(());
                }
                let number = if down {
                    let number = self.next_button_number;
                    self.next_button_number = number.checked_add(1).ok_or_else(|| {
                        "The input session has exhausted its event numbers.".to_string()
                    })?;
                    number
                } else {
                    *self
                        .held_buttons
                        .get(&button)
                        .ok_or_else(|| "The pointer button is not held.".to_string())?
                };
                let (kind, native_button) = mouse_button(button, down);
                let event = CGEvent::new_mouse_event(
                    Self::event_source()?,
                    kind,
                    bounds.point(self.position),
                    native_button,
                )
                .map_err(|()| "macOS could not create a pointer-button event.".to_string())?;
                event.set_integer_value_field(EventField::MOUSE_EVENT_NUMBER, number);
                event.set_integer_value_field(EventField::MOUSE_EVENT_CLICK_STATE, 1);
                event.set_flags(self.flags_with(None));
                if down {
                    self.held_buttons.insert(button, number);
                }
                self.post(event)?;
                if !down {
                    self.held_buttons.remove(&button);
                }
            }
            BackendInput::Key { code, state } => {
                let down = state == KeyState::Pressed;
                if down && self.held_keys.contains(&code) {
                    return Ok(());
                }
                let native = evdev_to_mac(code).ok_or_else(|| {
                    "This physical key is not supported by the macOS host.".to_string()
                })?;
                let event = CGEvent::new_keyboard_event(Self::event_source()?, native, down)
                    .map_err(|()| "macOS could not create a keyboard event.".to_string())?;
                event.set_flags(self.flags_with(Some((code, down))));
                if is_modifier(code) {
                    event.set_type(CGEventType::FlagsChanged);
                }
                if down {
                    self.held_keys.insert(code);
                }
                self.post(event)?;
                if !down {
                    self.held_keys.remove(&code);
                }
            }
            BackendInput::KeyRepeat { code } => {
                if !self.held_keys.contains(&code) || is_modifier(code) {
                    return Err("Only an already held non-modifier key can repeat.".into());
                }
                let native = evdev_to_mac(code).ok_or_else(|| {
                    "This physical key is not supported by the macOS host.".to_string()
                })?;
                let event = CGEvent::new_keyboard_event(Self::event_source()?, native, true)
                    .map_err(|()| "macOS could not create a repeated key event.".to_string())?;
                event.set_integer_value_field(EventField::KEYBOARD_EVENT_AUTOREPEAT, 1);
                event.set_flags(self.flags_with(None));
                self.post(event)?;
            }
            BackendInput::CommittedText { text } => {
                validate_text(&text)?;
                if !self.held_keys.is_empty() {
                    return Err("Release held keys before committing text.".into());
                }
                for chunk in unicode_chunks(&text) {
                    self.observe(false)?;
                    // Prepare both halves before posting; the synchronous pair
                    // cannot be cancelled at an await with a synthetic key held.
                    let down = CGEvent::new_keyboard_event(Self::event_source()?, 0, true)
                        .map_err(|()| "macOS could not create a text event.".to_string())?;
                    let up = CGEvent::new_keyboard_event(Self::event_source()?, 0, false)
                        .map_err(|()| "macOS could not create a text release.".to_string())?;
                    down.set_string(chunk);
                    up.set_string(chunk);
                    down.set_flags(CGEventFlags::empty());
                    up.set_flags(CGEventFlags::empty());
                    self.post(down)?;
                    self.post(up)?;
                }
            }
            BackendInput::Scroll { axis, steps } => {
                if steps == 0 {
                    return Ok(());
                }
                let amount = -i32::from(steps);
                let (vertical, horizontal) = match axis {
                    ScrollAxis::Vertical => (amount, 0),
                    ScrollAxis::Horizontal => (0, amount),
                };
                let event = CGEvent::new_scroll_event(
                    Self::event_source()?,
                    ScrollEventUnit::LINE,
                    2,
                    vertical,
                    horizontal,
                    0,
                )
                .map_err(|()| "macOS could not create a scroll event.".to_string())?;
                event.set_location(bounds.point(self.position));
                event.set_flags(self.flags_with(None));
                self.post(event)?;
            }
        }
        Ok(())
    }
}

impl InputSink for MacInputSink {
    fn capabilities(&self) -> InputCapabilities {
        if self.inner.is_retired() {
            return InputCapabilities::default();
        }
        InputCapabilities {
            committed_text: true,
            key_repeat: true,
        }
    }

    fn retire_for_cleanup(&mut self) -> Result<(), String> {
        self.inner.retire_for_cleanup()
    }

    fn send(&mut self, input: BackendInput) -> impl Future<Output = Result<(), String>> + Send {
        // No foreign CoreGraphics object or borrowed self survives in the future.
        ready(self.inner.dispatch(input))
    }
}

impl InputSink for MacDisplayInputSink {
    fn capabilities(&self) -> InputCapabilities {
        if self.inner.is_retired() {
            return InputCapabilities::default();
        }
        InputCapabilities {
            committed_text: true,
            key_repeat: true,
        }
    }

    fn retire_for_cleanup(&mut self) -> Result<(), String> {
        self.inner.retire_for_cleanup()
    }

    fn send(&mut self, input: BackendInput) -> impl Future<Output = Result<(), String>> + Send {
        ready(self.inner.dispatch(input))
    }
}

impl Drop for MacInputCore {
    fn drop(&mut self) {
        self.enabled = false;
        // Explicit pause/release_all returns the report. Drop is only a final
        // attempt; it must not be presented as confirmed remote consumption.
        let _ = self.release_all();
    }
}

fn resolve_display_observation(
    observation: DisplayObservation,
    release: bool,
    last_bounds: Option<LogicalRect>,
) -> Result<LogicalRect, String> {
    if observation.display_instance_matches {
        if let Some(bounds) = observation.bounds.and_then(|bounds| bounds.validate().ok()) {
            if let Some(previous) = last_bounds {
                if bounds != previous {
                    if release {
                        return Ok(previous);
                    }
                    return Err(
                        "The shared display geometry changed; start a new control session.".into(),
                    );
                }
            }
            return Ok(bounds);
        }
    }
    if release {
        // A display can be unplugged while a global key/button is held. Only
        // known release events may use the retained coordinates; no new input is
        // sent to a replacement display or after the selected source disappears.
        return last_bounds
            .ok_or_else(|| "No validated display coordinates remain for release.".into());
    }
    Err("The selected display or its current coordinates are unavailable.".into())
}

fn resolve_observation(
    observation: WindowObservation,
    release: bool,
    last_bounds: Option<LogicalRect>,
) -> Result<LogicalRect, String> {
    if !observation.process_instance_matches {
        return Err("The selected application instance is no longer available.".into());
    }
    if release {
        // Only known held events enter this branch. Releasing the same retained
        // process after its window closes prevents stuck input without sending
        // new actions to another window. Process-instance validation stays live.
        return last_bounds
            .ok_or_else(|| "No validated input coordinates remain for release.".into());
    }
    if !observation.window_matches {
        return Err("The selected window is no longer available.".into());
    }
    if !observation.focused {
        return Err("Remote control is paused because the selected window lost focus.".into());
    }
    let bounds = observation
        .bounds
        .ok_or_else(|| "The selected window coordinates are unavailable.".to_string())?
        .validate()?;
    if last_bounds.is_some_and(|previous| bounds != previous) {
        return Err("The shared window geometry changed; start a new control session.".into());
    }
    Ok(bounds)
}

fn mouse_button(button: PointerButton, down: bool) -> (CGEventType, CGMouseButton) {
    match (button, down) {
        (PointerButton::Left, true) => (CGEventType::LeftMouseDown, CGMouseButton::Left),
        (PointerButton::Left, false) => (CGEventType::LeftMouseUp, CGMouseButton::Left),
        (PointerButton::Right, true) => (CGEventType::RightMouseDown, CGMouseButton::Right),
        (PointerButton::Right, false) => (CGEventType::RightMouseUp, CGMouseButton::Right),
        (PointerButton::Middle, true) => (CGEventType::OtherMouseDown, CGMouseButton::Center),
        (PointerButton::Middle, false) => (CGEventType::OtherMouseUp, CGMouseButton::Center),
    }
}

fn is_modifier(code: u16) -> bool {
    matches!(code, 29 | 42 | 54 | 56 | 97 | 100 | 125 | 126)
}

fn modifier_flags(held: &BTreeSet<u16>, changed: Option<(u16, bool)>) -> CGEventFlags {
    let contains = |code| match changed {
        Some((changed_code, down)) if changed_code == code => down,
        _ => held.contains(&code),
    };
    let mut flags = CGEventFlags::empty();
    flags.set(
        CGEventFlags::CGEventFlagControl,
        contains(29) || contains(97),
    );
    flags.set(CGEventFlags::CGEventFlagShift, contains(42) || contains(54));
    flags.set(
        CGEventFlags::CGEventFlagAlternate,
        contains(56) || contains(100),
    );
    flags.set(
        CGEventFlags::CGEventFlagCommand,
        contains(125) || contains(126),
    );
    flags
}

fn validate_text(text: &str) -> Result<(), String> {
    if text.is_empty()
        || text.len() > 512
        || text.chars().count() > 128
        || text.chars().any(char::is_control)
    {
        return Err("Committed text exceeds the supported input limits.".into());
    }
    Ok(())
}

fn unicode_chunks(text: &str) -> Vec<&str> {
    let mut chunks = Vec::new();
    let mut start = 0;
    let mut units = 0;
    for (offset, character) in text.char_indices() {
        let next = character.len_utf16();
        if units + next > 20 {
            chunks.push(&text[start..offset]);
            start = offset;
            units = 0;
        }
        units += next;
    }
    if start < text.len() {
        chunks.push(&text[start..]);
    }
    chunks
}

/// Physical positions only. CapsLock, NumLock, Compose and media/system keys remain
/// unsupported until their distinct native semantics are implemented.
fn evdev_to_mac(code: u16) -> Option<u16> {
    Some(match code {
        1 => 0x35,
        2 => 0x12,
        3 => 0x13,
        4 => 0x14,
        5 => 0x15,
        6 => 0x17,
        7 => 0x16,
        8 => 0x1a,
        9 => 0x1c,
        10 => 0x19,
        11 => 0x1d,
        12 => 0x1b,
        13 => 0x18,
        14 => 0x33,
        15 => 0x30,
        16 => 0x0c,
        17 => 0x0d,
        18 => 0x0e,
        19 => 0x0f,
        20 => 0x11,
        21 => 0x10,
        22 => 0x20,
        23 => 0x22,
        24 => 0x1f,
        25 => 0x23,
        26 => 0x21,
        27 => 0x1e,
        28 => 0x24,
        29 => 0x3b,
        30 => 0x00,
        31 => 0x01,
        32 => 0x02,
        33 => 0x03,
        34 => 0x05,
        35 => 0x04,
        36 => 0x26,
        37 => 0x28,
        38 => 0x25,
        39 => 0x29,
        40 => 0x27,
        41 => 0x32,
        42 => 0x38,
        43 => 0x2a,
        44 => 0x06,
        45 => 0x07,
        46 => 0x08,
        47 => 0x09,
        48 => 0x0b,
        49 => 0x2d,
        50 => 0x2e,
        51 => 0x2b,
        52 => 0x2f,
        53 => 0x2c,
        54 => 0x3c,
        55 => 0x43,
        56 => 0x3a,
        57 => 0x31,
        59 => 0x7a,
        60 => 0x78,
        61 => 0x63,
        62 => 0x76,
        63 => 0x60,
        64 => 0x61,
        65 => 0x62,
        66 => 0x64,
        67 => 0x65,
        68 => 0x6d,
        71 => 0x59,
        72 => 0x5b,
        73 => 0x5c,
        74 => 0x4e,
        75 => 0x56,
        76 => 0x57,
        77 => 0x58,
        78 => 0x45,
        79 => 0x53,
        80 => 0x54,
        81 => 0x55,
        82 => 0x52,
        83 => 0x41,
        86 => 0x0a,
        87 => 0x67,
        88 => 0x6f,
        96 => 0x4c,
        97 => 0x3e,
        98 => 0x4b,
        100 => 0x3d,
        102 => 0x73,
        103 => 0x7e,
        104 => 0x74,
        105 => 0x7b,
        106 => 0x7c,
        107 => 0x77,
        108 => 0x7d,
        109 => 0x79,
        111 => 0x75,
        125 => 0x37,
        126 => 0x36,
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn synthetic_core(target: NativeTarget) -> MacInputCore {
        MacInputCore {
            target,
            enabled: true,
            position: (123, 456),
            last_bounds: Some(LogicalRect {
                x: -800.0,
                y: 20.0,
                width: 800.0,
                height: 600.0,
            }),
            held_keys: BTreeSet::new(),
            held_buttons: BTreeMap::new(),
            next_button_number: 3,
        }
    }

    fn synthetic_binding() -> ControlBinding {
        ControlBinding {
            local_account: "synthetic-local".into(),
            remote_account: "synthetic-remote".into(),
            session_id: "synthetic-session".into(),
            generation: 1,
        }
    }

    #[test]
    fn retirement_drops_display_guard_and_keeps_only_release_state() {
        let capture = std::sync::Arc::new(());
        let weak = std::sync::Arc::downgrade(&capture);
        let mut core = synthetic_core(NativeTarget::Display {
            target: HostSelectedDisplay::from_host_selection(
                synthetic_binding(),
                1,
                "synthetic-display".into(),
            )
            .unwrap(),
            guard: Box::new(move |_| {
                let _ = &capture;
                panic!("Retirement must not inspect the native capture")
            }),
        });
        core.held_keys.insert(30);
        core.held_buttons.insert(PointerButton::Left, 2);
        let first = core.retire_for_cleanup();
        let second = core.retire_for_cleanup();
        let release_bounds = core.source_bounds(true);
        // Remove synthetic held state before assertions or Drop; no test sends input.
        let keys = std::mem::take(&mut core.held_keys);
        let buttons = std::mem::take(&mut core.held_buttons);
        assert!(first.is_ok() && second.is_ok());
        assert!(weak.upgrade().is_none());
        assert!(matches!(core.target, NativeTarget::RetiredDisplay));
        assert!(!core.enabled);
        assert_eq!(keys, BTreeSet::from([30]));
        assert_eq!(buttons, BTreeMap::from([(PointerButton::Left, 2)]));
        assert_eq!(release_bounds.unwrap(), core.last_bounds.unwrap());
        assert_eq!(core.position, (123, 456));
    }

    #[test]
    fn retired_display_cannot_resume_or_admit_new_input() {
        let mut core = synthetic_core(NativeTarget::RetiredDisplay);
        core.enabled = false;
        assert!(core.resume_after_local_consent().is_err());
        assert!(core.source_bounds(false).is_err());
        for input in [
            BackendInput::PointerMove { x: 0, y: 0 },
            BackendInput::Key {
                code: 30,
                state: KeyState::Pressed,
            },
            BackendInput::KeyRepeat { code: 30 },
            BackendInput::CommittedText {
                text: "test".into(),
            },
        ] {
            assert!(core.dispatch(input).is_err());
        }
        assert!(
            core.dispatch(BackendInput::Key {
                code: 30,
                state: KeyState::Released,
            })
            .is_ok()
        );
        let sink = MacDisplayInputSink { inner: core };
        assert!(sink.target().is_none());
        assert_eq!(sink.capabilities(), InputCapabilities::default());
    }

    #[test]
    fn retired_window_drops_guard_and_preserves_unreleasable_ledger() {
        let capture = std::sync::Arc::new(());
        let weak = std::sync::Arc::downgrade(&capture);
        let mut core = synthetic_core(NativeTarget::Window {
            target: HostSelectedWindow::from_host_selection(
                synthetic_binding(),
                1,
                1,
                "synthetic-process-instance".into(),
            )
            .unwrap(),
            guard: Box::new(move |_| {
                let _ = &capture;
                panic!("Retirement must not inspect a process")
            }),
        });
        core.held_keys.insert(30);
        let first = core.retire_for_cleanup();
        let second = core.retire_for_cleanup();
        let bounds = core.source_bounds(true);
        let keys = std::mem::take(&mut core.held_keys);
        assert!(first.is_err() && second.is_err());
        assert!(bounds.is_err());
        assert!(weak.upgrade().is_none());
        assert!(matches!(core.target, NativeTarget::RetiredWindow));
        assert_eq!(keys, BTreeSet::from([30]));
        assert!(core.resume_after_local_consent().is_err());
    }

    #[test]
    fn source_coordinates_use_native_bounds_and_stay_inside() {
        let rect = LogicalRect {
            x: -1200.0,
            y: 80.0,
            width: 800.0,
            height: 600.0,
        };
        let first = rect.point((0, 0));
        let last = rect.point((u16::MAX, u16::MAX));
        assert_eq!((first.x, first.y), (-1200.0, 80.0));
        assert_eq!((last.x, last.y), (-401.0, 679.0));
        assert!(
            LogicalRect {
                width: f64::NAN,
                ..rect
            }
            .validate()
            .is_err()
        );
    }

    #[test]
    fn releasing_one_shift_keeps_the_other_shift_modifier() {
        let held = BTreeSet::from([42, 54]);
        assert!(modifier_flags(&held, Some((42, false))).contains(CGEventFlags::CGEventFlagShift));
        assert!(
            !modifier_flags(&BTreeSet::from([42]), Some((42, false)))
                .contains(CGEventFlags::CGEventFlagShift)
        );
    }

    #[test]
    fn closed_window_allows_only_releases_to_the_retained_process() {
        let rect = LogicalRect {
            x: 10.0,
            y: 20.0,
            width: 400.0,
            height: 300.0,
        };
        let closed = WindowObservation {
            process_instance_matches: true,
            window_matches: false,
            focused: false,
            bounds: None,
        };
        assert_eq!(resolve_observation(closed, true, Some(rect)).unwrap(), rect);
        assert!(resolve_observation(closed, false, Some(rect)).is_err());
        assert!(
            resolve_observation(
                WindowObservation {
                    process_instance_matches: false,
                    ..closed
                },
                true,
                Some(rect),
            )
            .is_err()
        );
        assert!(resolve_observation(closed, true, None).is_err());
    }

    #[test]
    fn moved_window_releases_at_its_retained_coordinates() {
        let old = LogicalRect {
            x: 10.0,
            y: 20.0,
            width: 400.0,
            height: 300.0,
        };
        let observation = WindowObservation {
            process_instance_matches: true,
            window_matches: true,
            focused: true,
            bounds: Some(LogicalRect {
                x: 510.0,
                width: 200.0,
                ..old
            }),
        };
        assert_eq!(
            resolve_observation(observation, true, Some(old)).unwrap(),
            old
        );
        assert!(resolve_observation(observation, false, Some(old)).is_err());
    }

    #[test]
    fn removed_display_allows_only_known_global_releases() {
        let rect = LogicalRect {
            x: -1920.0,
            y: 0.0,
            width: 1920.0,
            height: 1080.0,
        };
        let removed = DisplayObservation {
            display_instance_matches: false,
            bounds: None,
        };
        assert_eq!(
            resolve_display_observation(removed, true, Some(rect)).unwrap(),
            rect
        );
        assert!(resolve_display_observation(removed, false, Some(rect)).is_err());
        assert!(resolve_display_observation(removed, true, None).is_err());
        let resized = LogicalRect {
            width: 1280.0,
            ..rect
        };
        assert!(
            resolve_display_observation(
                DisplayObservation {
                    display_instance_matches: true,
                    bounds: Some(resized)
                },
                false,
                Some(rect),
            )
            .is_err()
        );
        assert_eq!(
            resolve_display_observation(
                DisplayObservation {
                    display_instance_matches: true,
                    bounds: Some(resized)
                },
                true,
                Some(rect),
            )
            .unwrap(),
            rect
        );
    }

    #[test]
    fn unicode_chunking_preserves_supplementary_characters() {
        let text = format!("{}{}", "a".repeat(19), "\u{1f642}".repeat(2));
        let chunks = unicode_chunks(&text);
        assert_eq!(chunks.concat(), text);
        assert!(
            chunks
                .iter()
                .all(|chunk| chunk.encode_utf16().count() <= 20)
        );
        assert_eq!(chunks.len(), 2);
        assert!(validate_text("line\nfeed").is_err());
    }

    #[test]
    fn physical_mapping_does_not_treat_wire_codes_as_macos_codes() {
        assert_eq!(evdev_to_mac(30), Some(0));
        assert_eq!(evdev_to_mac(125), Some(0x37));
        assert_eq!(evdev_to_mac(126), Some(0x36));
        assert_eq!(evdev_to_mac(0), None);
        assert_eq!(evdev_to_mac(58), None);
        assert_eq!(evdev_to_mac(69), None);
        assert_eq!(evdev_to_mac(255), None);
    }
}
