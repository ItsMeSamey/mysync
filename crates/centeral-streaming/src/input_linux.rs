#![forbid(unsafe_code)]

// Compiled only on Linux with ashpd's remote_desktop feature.
use super::input::{
    BackendInput, InputCapabilities, InputSink, KeyState, PointerButton, ScrollAxis,
};
use ashpd::desktop::{
    Session,
    remote_desktop::{Axis, KeyState as PortalKeyState, RemoteDesktop},
};
use std::collections::BTreeSet;
use std::sync::Arc;
use std::time::Duration;

const CALL_TIMEOUT: Duration = Duration::from_secs(1);

/// Uses only the user-approved session shared with the capture owner.
/// The owner closes that session after InputHost::shutdown and capture join.
pub struct PortalInputSink {
    portal: Arc<RemoteDesktop>,
    session: Arc<Session<RemoteDesktop>>,
    stream_node: u32,
    logical_width: u32,
    logical_height: u32,
    held_keysyms: BTreeSet<i32>,
    input_admitted: Arc<dyn Fn() -> bool + Send + Sync>,
}

impl PortalInputSink {
    pub fn new(
        portal: Arc<RemoteDesktop>,
        session: Arc<Session<RemoteDesktop>>,
        stream_node: u32,
        logical_size: (u32, u32),
        input_admitted: Arc<dyn Fn() -> bool + Send + Sync>,
    ) -> Result<Self, String> {
        let (width, height) = logical_size;
        if width == 0 || height == 0 || width > 65_536 || height > 65_536 {
            return Err("selected desktop has no supported logical coordinate space".into());
        }
        if !input_admitted() {
            return Err(
                "desktop control permission or source geometry is no longer current".into(),
            );
        }
        Ok(Self {
            portal,
            session,
            stream_node,
            logical_width: width,
            logical_height: height,
            held_keysyms: BTreeSet::new(),
            input_admitted,
        })
    }

    async fn send_to_portal(&mut self, input: BackendInput) -> Result<(), String> {
        match input {
            BackendInput::PointerMove { x, y } => {
                let x = normalized_coordinate(x, self.logical_width);
                let y = normalized_coordinate(y, self.logical_height);
                self.portal
                    .notify_pointer_motion_absolute(
                        &self.session,
                        self.stream_node,
                        x,
                        y,
                        Default::default(),
                    )
                    .await
                    .map_err(portal_error)
            }
            BackendInput::PointerButton { button, state } => {
                let button = match button {
                    PointerButton::Left => 0x110,
                    PointerButton::Right => 0x111,
                    PointerButton::Middle => 0x112,
                };
                self.portal
                    .notify_pointer_button(
                        &self.session,
                        button,
                        portal_state(state),
                        Default::default(),
                    )
                    .await
                    .map_err(portal_error)
            }
            BackendInput::Key { code, state } => self
                .portal
                .notify_keyboard_keycode(
                    &self.session,
                    i32::from(code),
                    portal_state(state),
                    Default::default(),
                )
                .await
                .map_err(portal_error),
            BackendInput::Scroll { axis, steps } => {
                let axis = match axis {
                    ScrollAxis::Vertical => Axis::Vertical,
                    ScrollAxis::Horizontal => Axis::Horizontal,
                };
                self.portal
                    .notify_pointer_axis_discrete(
                        &self.session,
                        axis,
                        i32::from(steps),
                        Default::default(),
                    )
                    .await
                    .map_err(portal_error)
            }
            BackendInput::KeyRepeat { .. } => {
                Err("the desktop portal has no explicit key-repeat operation".into())
            }
            BackendInput::CommittedText { text } => {
                for character in text.chars() {
                    if !(self.input_admitted)() {
                        return Err("desktop control permission or source geometry changed".into());
                    }
                    let keysym = unicode_keysym(character)
                        .ok_or_else(|| "unsupported committed text character".to_string())?;
                    self.held_keysyms.insert(keysym);
                    self.portal
                        .notify_keyboard_keysym(
                            &self.session,
                            keysym,
                            PortalKeyState::Pressed,
                            Default::default(),
                        )
                        .await
                        .map_err(portal_error)?;
                    self.portal
                        .notify_keyboard_keysym(
                            &self.session,
                            keysym,
                            PortalKeyState::Released,
                            Default::default(),
                        )
                        .await
                        .map_err(portal_error)?;
                    self.held_keysyms.remove(&keysym);
                }
                Ok(())
            }
        }
    }
}

impl InputSink for PortalInputSink {
    fn capabilities(&self) -> InputCapabilities {
        // Unicode keysyms are a supported operation; actual editor/IME results
        // still need native qualification. Holding a key does not guarantee repeat.
        InputCapabilities {
            committed_text: true,
            key_repeat: false,
        }
    }

    fn pending_transient(&self) -> usize {
        self.held_keysyms.len()
    }

    async fn release_transient(&mut self) -> Result<(), String> {
        let symbols: Vec<_> = self.held_keysyms.iter().copied().collect();
        let mut errors = Vec::new();
        for keysym in symbols {
            match self
                .portal
                .notify_keyboard_keysym(
                    &self.session,
                    keysym,
                    PortalKeyState::Released,
                    Default::default(),
                )
                .await
            {
                Ok(()) => {
                    self.held_keysyms.remove(&keysym);
                }
                Err(error) => errors.push(portal_error(error)),
            }
        }
        if errors.is_empty() {
            Ok(())
        } else {
            Err(errors.join("; "))
        }
    }

    async fn send(&mut self, input: BackendInput) -> Result<(), String> {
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
        if !release && !(self.input_admitted)() {
            return Err("desktop control permission or source geometry changed".into());
        }
        match tokio::time::timeout(CALL_TIMEOUT, self.send_to_portal(input)).await {
            Ok(Ok(())) => Ok(()),
            Ok(Err(error)) => Err(error),
            Err(_) => Err("desktop input portal did not confirm the event in time".into()),
        }
    }
}

fn portal_error(error: ashpd::Error) -> String {
    format!("desktop input portal: {error}")
}

fn unicode_keysym(character: char) -> Option<i32> {
    let scalar = u32::from(character);
    match scalar {
        0x20..=0x7e | 0xa0..=0xff => Some(scalar as i32),
        0x100..=0x10ffff => Some((0x0100_0000 | scalar) as i32),
        _ => None,
    }
}

fn portal_state(state: KeyState) -> PortalKeyState {
    match state {
        KeyState::Pressed => PortalKeyState::Pressed,
        KeyState::Released => PortalKeyState::Released,
    }
}

fn normalized_coordinate(position: u16, logical_size: u32) -> f64 {
    f64::from(position) * f64::from(logical_size.saturating_sub(1)) / f64::from(u16::MAX)
}

#[cfg(test)]
mod tests {
    use super::{normalized_coordinate, unicode_keysym};

    #[test]
    fn pointer_targets_selected_logical_geometry_not_encoded_pixel_size() {
        // A 3840-wide capture may describe a 1920-wide logical desktop.
        assert_eq!(normalized_coordinate(0, 1920), 0.0);
        assert_eq!(normalized_coordinate(u16::MAX, 1920), 1919.0);
        assert_eq!(normalized_coordinate(u16::MAX, 1), 0.0);
    }

    #[test]
    fn unicode_uses_xkb_symbols_not_physical_keycodes() {
        assert_eq!(unicode_keysym('A'), Some(0x41));
        assert_eq!(unicode_keysym('\u{e9}'), Some(0xe9));
        assert_eq!(unicode_keysym('\u{20ac}'), Some(0x0100_20ac));
        assert_eq!(unicode_keysym('\u{1f642}'), Some(0x0101_f642));
        assert_eq!(unicode_keysym('\n'), None);
        assert_eq!(unicode_keysym('\u{7f}'), None);
        assert_eq!(unicode_keysym('\u{85}'), None);
    }
}
