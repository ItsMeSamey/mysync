#![forbid(unsafe_code)]

//! Serialized Windows input sink. The common InputHost supplies authenticated
//! peer/generation/sequence validation, ordered boundaries and release tracking.

#[cfg(target_os = "windows")]
mod platform {
    use super::super::input::{
        BackendInput, InputCapabilities, InputSink, KeyState, PointerButton, ScrollAxis,
    };
    use super::super::windows_capture::{CaptureBinding, PrimaryDisplayGrant};
    use enigo::{Axis, Button, Coordinate, Direction, Enigo, Key, Keyboard, Mouse, Settings};
    use std::collections::BTreeSet;

    pub const COMMITTED_TEXT_UNAVAILABLE: &str =
        "Windows text entry requires the reviewed Unicode input adapter";

    pub struct WindowsInput {
        grant: Option<PrimaryDisplayGrant>,
        binding: Option<CaptureBinding>,
        enigo: Enigo,
        held_buttons: BTreeSet<u8>,
        held_keys: BTreeSet<u16>,
        pending_unicode: Vec<u16>,
        revoked: bool,
    }

    impl WindowsInput {
        pub fn new(grant: PrimaryDisplayGrant, expected: CaptureBinding) -> Result<Self, String> {
            grant.validate_for(&expected)?;
            let enigo = Enigo::new(&Settings {
                release_keys_when_dropped: true,
                open_prompt_to_get_permissions: false,
                ..Settings::default()
            })
            .map_err(|error| error.to_string())?;
            let input = Self {
                grant: Some(grant),
                binding: Some(expected),
                enigo,
                held_buttons: BTreeSet::new(),
                held_keys: BTreeSet::new(),
                pending_unicode: Vec::new(),
                revoked: false,
            };
            input.geometry()?;
            Ok(input)
        }

        fn geometry(&self) -> Result<(i32, i32), String> {
            if self.revoked {
                return Err("desktop control is paused".into());
            }
            let grant = self.grant.as_ref().ok_or("desktop control is retired")?;
            let binding = self.binding.as_ref().ok_or("desktop control is retired")?;
            let (width, height) = grant.validate_for(binding)?;
            let actual = self
                .enigo
                .main_display()
                .map_err(|error| error.to_string())?;
            let expected = (
                i32::try_from(width).map_err(|_| "display width is unsupported")?,
                i32::try_from(height).map_err(|_| "display height is unsupported")?,
            );
            if actual != expected || actual.0 < 2 || actual.1 < 2 {
                return Err("display scaling or layout changed; share the display again".into());
            }
            Ok(actual)
        }

        fn apply(&mut self, input: BackendInput) -> Result<(), String> {
            let releasing = matches!(
                input,
                BackendInput::PointerButton {
                    state: KeyState::Released,
                    ..
                } | BackendInput::Key {
                    state: KeyState::Released,
                    ..
                }
            );
            if !releasing {
                self.geometry()?;
                if !self.pending_unicode.is_empty() {
                    return Err("Windows text delivery is uncertain; control is paused".into());
                }
            }
            match input {
                BackendInput::PointerMove { x, y } => {
                    let (width, height) = self.geometry()?;
                    self.enigo
                        .move_mouse(
                            normalized_pixel(x, width),
                            normalized_pixel(y, height),
                            Coordinate::Abs,
                        )
                        .map_err(|error| error.to_string())
                }
                BackendInput::PointerButton { button, state } => {
                    let (id, button) = match button {
                        PointerButton::Left => (0, Button::Left),
                        PointerButton::Right => (1, Button::Right),
                        PointerButton::Middle => (2, Button::Middle),
                    };
                    match state {
                        KeyState::Pressed => {
                            if self.held_buttons.contains(&id) {
                                return Ok(());
                            }
                            // Retain possible partial delivery until an explicit successful release.
                            self.held_buttons.insert(id);
                            self.enigo
                                .button(button, Direction::Press)
                                .map_err(|error| error.to_string())
                        }
                        KeyState::Released => {
                            if !self.held_buttons.contains(&id) {
                                return Ok(());
                            }
                            self.enigo
                                .button(button, Direction::Release)
                                .map_err(|error| error.to_string())?;
                            self.held_buttons.remove(&id);
                            Ok(())
                        }
                    }
                }
                BackendInput::Key { code, state } => {
                    dispatch_key(&mut self.held_keys, code, state, |key, direction| {
                        send_key(&mut self.enigo, key, direction)
                    })
                }
                BackendInput::KeyRepeat { code } => {
                    if !self.held_keys.contains(&code) {
                        return Err("only a held key can repeat".into());
                    }
                    let key = evdev_key(code)
                        .ok_or_else(|| format!("keyboard key {code} is unsupported on Windows"))?;
                    // Enigo 0.6.1 appends to its held Vec on every Press. A one-event
                    // sender bounds that allocation without releasing/repressing the key.
                    // Its Windows constructor initializes state only; Drop emits nothing.
                    let mut repeat = Enigo::new(&Settings {
                        release_keys_when_dropped: false,
                        open_prompt_to_get_permissions: false,
                        windows_dw_extra_info: Some(self.enigo.get_marker_value()),
                        ..Settings::default()
                    })
                    .map_err(|error| error.to_string())?;
                    send_key(&mut repeat, key, Direction::Press)
                }
                BackendInput::CommittedText { text } => self.commit_text(&text),
                BackendInput::Scroll { axis, steps } => {
                    let axis = match axis {
                        ScrollAxis::Vertical => Axis::Vertical,
                        ScrollAxis::Horizontal => Axis::Horizontal,
                    };
                    self.enigo
                        .scroll(i32::from(steps), axis)
                        .map_err(|error| error.to_string())
                }
            }
        }

        #[cfg(not(feature = "windows-unicode"))]
        fn commit_text(&mut self, _text: &str) -> Result<(), String> {
            Err(COMMITTED_TEXT_UNAVAILABLE.into())
        }

        // This feature may be enabled only with the reviewed pinned dependency patch.
        // Do not call upstream text(): its supplementary-character key-up is incorrect
        // and it does not expose precise partial-delivery information.
        #[cfg(feature = "windows-unicode")]
        fn commit_text(&mut self, text: &str) -> Result<(), String> {
            if text.is_empty()
                || text.len() > 512
                || text.chars().count() > 128
                || text.chars().any(char::is_control)
            {
                return Err("committed text is outside the input contract".into());
            }
            self.pending_unicode = text.encode_utf16().collect();
            let report = match self.enigo.unicode_text(text) {
                Ok(report) => report,
                Err(error) => {
                    // The patched API guarantees Err only before native submission.
                    self.pending_unicode.clear();
                    return Err(error.to_string());
                }
            };
            if report.inserted == report.requested && report.error.is_none() {
                self.pending_unicode.clear();
                return Ok(());
            }
            Err(format!(
                "Windows text delivery is uncertain ({} of {} events); do not retry: {}",
                report.inserted,
                report.requested,
                report
                    .error
                    .unwrap_or_else(|| "partial native delivery".into()),
            ))
        }

        #[cfg(not(feature = "windows-unicode"))]
        fn release_unicode(&mut self) -> Result<(), String> {
            if self.pending_unicode.is_empty() {
                Ok(())
            } else {
                Err("Windows text release remains unconfirmed".into())
            }
        }

        #[cfg(feature = "windows-unicode")]
        fn release_unicode(&mut self) -> Result<(), String> {
            if self.pending_unicode.is_empty() {
                return Ok(());
            }
            // Up-only Unicode events cannot replay committed text. Retain all units
            // until every requested release was submitted, including on cancellation.
            let report = self
                .enigo
                .release_unicode_units(&self.pending_unicode)
                .map_err(|error| error.to_string())?;
            if report.inserted == report.requested && report.error.is_none() {
                self.pending_unicode.clear();
                Ok(())
            } else {
                Err(format!(
                    "Windows text release is unconfirmed ({} of {} events): {}",
                    report.inserted,
                    report.requested,
                    report
                        .error
                        .unwrap_or_else(|| "partial native delivery".into()),
                ))
            }
        }

        /// Local revoke is immediate; releases are still admitted afterward.
        pub fn revoke(&mut self) -> Vec<String> {
            self.revoked = true;
            self.release_all()
        }

        pub fn release_all(&mut self) -> Vec<String> {
            let mut errors = Vec::new();
            // End pointer drags before releasing their modifiers, including in
            // the fallback path when the common host's orderly shutdown failed.
            for id in self.held_buttons.iter().copied().collect::<Vec<_>>() {
                let button = match id {
                    0 => PointerButton::Left,
                    1 => PointerButton::Right,
                    _ => PointerButton::Middle,
                };
                if let Err(error) = self.apply(BackendInput::PointerButton {
                    button,
                    state: KeyState::Released,
                }) {
                    errors.push(error);
                }
            }
            let mut keys = self.held_keys.iter().copied().collect::<Vec<_>>();
            keys.sort_by_key(|code| (is_modifier(*code), *code));
            for code in keys {
                if let Err(error) = self.apply(BackendInput::Key {
                    code,
                    state: KeyState::Released,
                }) {
                    errors.push(error);
                }
            }
            if let Err(error) = self.release_unicode() {
                errors.push(error);
            }
            errors
        }

        pub fn released(&self) -> bool {
            self.held_keys.is_empty()
                && self.held_buttons.is_empty()
                && self.pending_unicode.is_empty()
        }
    }

    impl InputSink for WindowsInput {
        fn retire_for_cleanup(&mut self) -> Result<(), String> {
            // Pure ownership retirement: do not send input here. Known releases
            // bypass geometry() and retain only the native sink and held ledger.
            self.revoked = true;
            self.grant = None;
            self.binding = None;
            Ok(())
        }

        fn capabilities(&self) -> InputCapabilities {
            InputCapabilities {
                committed_text: cfg!(feature = "windows-unicode"),
                key_repeat: true,
            }
        }

        fn pending_transient(&self) -> usize {
            self.pending_unicode.len()
        }

        async fn release_transient(&mut self) -> Result<(), String> {
            self.release_unicode()
        }

        async fn send(&mut self, input: BackendInput) -> Result<(), String> {
            self.apply(input)
        }
    }

    impl Drop for WindowsInput {
        fn drop(&mut self) {
            let _ = self.revoke();
        }
    }

    fn normalized_pixel(value: u16, extent: i32) -> i32 {
        ((i64::from(value) * i64::from(extent - 1) + 32_767) / 65_535) as i32
    }

    fn is_modifier(code: u16) -> bool {
        matches!(code, 29 | 42 | 54 | 56 | 97 | 100 | 125 | 126)
    }

    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    enum NativeKey {
        Scan(u16),
        Virtual(Key),
    }

    fn dispatch_key(
        held: &mut BTreeSet<u16>,
        code: u16,
        state: KeyState,
        mut send: impl FnMut(NativeKey, Direction) -> Result<(), String>,
    ) -> Result<(), String> {
        // InputHost provisionally records a down before calling the native sink.
        // A rejected mapping never reached the OS and has no native release debt.
        if state == KeyState::Released && !held.contains(&code) {
            return Ok(());
        }
        let key = evdev_key(code)
            .ok_or_else(|| format!("keyboard key {code} is unsupported on Windows"))?;
        match state {
            KeyState::Pressed => {
                if !held.insert(code) {
                    return Ok(());
                }
                // Insert before the send: an error can still mean partial delivery.
                send(key, Direction::Press)
            }
            KeyState::Released => {
                send(key, Direction::Release)?;
                held.remove(&code);
                Ok(())
            }
        }
    }

    fn send_key(enigo: &mut Enigo, key: NativeKey, direction: Direction) -> Result<(), String> {
        match key {
            NativeKey::Scan(scan) => enigo.raw(scan, direction),
            NativeKey::Virtual(key) => enigo.key(key, direction),
        }
        .map_err(|error| error.to_string())
    }

    /// Explicit Linux-evdev -> Set1 positions. The reviewed Enigo patch preserves
    /// the E0 prefix for keypad Enter instead of guessing it from VK_RETURN.
    /// Other extended/keypad keys retain their verified named virtual-key mapping.
    fn evdev_key(code: u16) -> Option<NativeKey> {
        let scan = match code {
            1 => 0x01,
            2 => 0x02,
            3 => 0x03,
            4 => 0x04,
            5 => 0x05,
            6 => 0x06,
            7 => 0x07,
            8 => 0x08,
            9 => 0x09,
            10 => 0x0a,
            11 => 0x0b,
            12 => 0x0c,
            13 => 0x0d,
            14 => 0x0e,
            15 => 0x0f,
            16 => 0x10,
            17 => 0x11,
            18 => 0x12,
            19 => 0x13,
            20 => 0x14,
            21 => 0x15,
            22 => 0x16,
            23 => 0x17,
            24 => 0x18,
            25 => 0x19,
            26 => 0x1a,
            27 => 0x1b,
            28 => 0x1c,
            29 => 0x1d,
            30 => 0x1e,
            31 => 0x1f,
            32 => 0x20,
            33 => 0x21,
            34 => 0x22,
            35 => 0x23,
            36 => 0x24,
            37 => 0x25,
            38 => 0x26,
            39 => 0x27,
            40 => 0x28,
            41 => 0x29,
            42 => 0x2a,
            43 => 0x2b,
            44 => 0x2c,
            45 => 0x2d,
            46 => 0x2e,
            47 => 0x2f,
            48 => 0x30,
            49 => 0x31,
            50 => 0x32,
            51 => 0x33,
            52 => 0x34,
            53 => 0x35,
            54 => 0x36,
            56 => 0x38,
            57 => 0x39,
            58 => 0x3a,
            59 => 0x3b,
            60 => 0x3c,
            61 => 0x3d,
            62 => 0x3e,
            63 => 0x3f,
            64 => 0x40,
            65 => 0x41,
            66 => 0x42,
            67 => 0x43,
            68 => 0x44,
            70 => 0x46,
            86 => 0x56,
            87 => 0x57,
            88 => 0x58,
            96 => 0xe01c,
            _ => 0,
        };
        if scan != 0 {
            return Some(NativeKey::Scan(scan));
        }
        let vk = match code {
            55 => 0x6a,
            69 => 0x90,
            71 => 0x67,
            72 => 0x68,
            73 => 0x69,
            74 => 0x6d,
            75 => 0x64,
            76 => 0x65,
            77 => 0x66,
            78 => 0x6b,
            79 => 0x61,
            80 => 0x62,
            81 => 0x63,
            82 => 0x60,
            83 => 0x6e,
            97 => 0xa3,
            98 => 0x6f,
            99 => 0x2c,
            100 => 0xa5,
            102 => 0x24,
            103 => 0x26,
            104 => 0x21,
            105 => 0x25,
            106 => 0x27,
            107 => 0x23,
            108 => 0x28,
            109 => 0x22,
            110 => 0x2d,
            111 => 0x2e,
            125 => 0x5b,
            126 => 0x5c,
            127 => 0x5d,
            _ => return None,
        };
        Some(NativeKey::Virtual(Key::Other(vk)))
    }

    #[cfg(test)]
    mod tests {
        use super::*;
        use crate::input::{ControlBinding, InputEvent, InputGrants, InputHost, InputPacket};
        use std::sync::{Arc, Mutex};

        #[derive(Default)]
        struct NativeEvents {
            events: Vec<(NativeKey, Direction)>,
            fail_press: bool,
            fail_release: bool,
        }

        #[derive(Default)]
        struct KeySink {
            held: BTreeSet<u16>,
            native: Arc<Mutex<NativeEvents>>,
        }

        impl InputSink for KeySink {
            async fn send(&mut self, input: BackendInput) -> Result<(), String> {
                let BackendInput::Key { code, state } = input else {
                    return Err("key-only regression fixture".into());
                };
                dispatch_key(&mut self.held, code, state, |key, direction| {
                    let mut native = self.native.lock().unwrap();
                    native.events.push((key, direction));
                    if (matches!(direction, Direction::Press) && native.fail_press)
                        || (matches!(direction, Direction::Release) && native.fail_release)
                    {
                        return Err("synthetic uncertain native delivery".into());
                    }
                    Ok(())
                })
            }
        }

        fn binding() -> ControlBinding {
            ControlBinding {
                local_account: "fixture-local".into(),
                remote_account: "fixture-peer".into(),
                session_id: "fixture-session".into(),
                generation: 1,
            }
        }

        fn host(sink: KeySink) -> InputHost<KeySink> {
            InputHost::new(
                binding(),
                sink,
                InputGrants {
                    pointer: false,
                    keyboard: true,
                },
            )
        }

        fn packet(sequence: u64, input: InputEvent) -> InputPacket {
            InputPacket { sequence, input }
        }

        #[tokio::test]
        async fn unsupported_never_sent_key_leaves_no_cleanup_debt() {
            let sink = KeySink::default();
            let native = sink.native.clone();
            let mut first = host(sink);
            first
                .apply(&binding(), packet(1, InputEvent::Resume))
                .await
                .unwrap();
            assert!(
                first
                    .apply(
                        &binding(),
                        packet(
                            2,
                            InputEvent::Key {
                                code: 119, // Pause remains unsupported by this native mapping.
                                state: KeyState::Pressed,
                            }
                        )
                    )
                    .await
                    .is_err()
            );
            assert!(native.lock().unwrap().events.is_empty());
            assert_eq!(first.held_count(), (0, 0));
            assert!(first.shutdown().await.is_complete());
            assert!(first.shutdown().await.is_complete());
            assert!(native.lock().unwrap().events.is_empty());

            // A later session has no inherited native debt or disabled key mapping.
            let mut next_binding = binding();
            next_binding.session_id = "fixture-next-session".into();
            next_binding.generation += 1;
            let next_sink = KeySink::default();
            let next_native = next_sink.native.clone();
            let mut next = InputHost::new(
                next_binding.clone(),
                next_sink,
                InputGrants {
                    pointer: false,
                    keyboard: true,
                },
            );
            next.apply(&next_binding, packet(1, InputEvent::Resume))
                .await
                .unwrap();
            next.apply(
                &next_binding,
                packet(
                    2,
                    InputEvent::Key {
                        code: 96,
                        state: KeyState::Pressed,
                    },
                ),
            )
            .await
            .unwrap();
            assert_eq!(next.held_count(), (1, 0));
            assert!(next.shutdown().await.is_complete());
            assert!(matches!(
                next_native.lock().unwrap().events.as_slice(),
                [
                    (NativeKey::Scan(0xe01c), Direction::Press),
                    (NativeKey::Scan(0xe01c), Direction::Release)
                ]
            ));
        }

        #[tokio::test]
        async fn attempted_native_key_keeps_debt_until_release_succeeds() {
            let sink = KeySink::default();
            let native = sink.native.clone();
            {
                let mut events = native.lock().unwrap();
                events.fail_press = true;
                events.fail_release = true;
            }
            let mut host = host(sink);
            host.apply(&binding(), packet(1, InputEvent::Resume))
                .await
                .unwrap();
            assert!(
                host.apply(
                    &binding(),
                    packet(
                        2,
                        InputEvent::Key {
                            code: 30,
                            state: KeyState::Pressed,
                        }
                    )
                )
                .await
                .is_err()
            );
            assert_eq!(host.held_count(), (1, 0));
            let failed = host.shutdown().await;
            assert!(!failed.is_complete());
            assert_eq!(failed.unreleased_keys, 1);
            native.lock().unwrap().fail_release = false;
            assert!(host.shutdown().await.is_complete());
            assert_eq!(host.held_count(), (0, 0));
            let native = native.lock().unwrap();
            assert!(matches!(native.events.first(), Some((_, Direction::Press))));
            assert!(matches!(
                native.events.last(),
                Some((_, Direction::Release))
            ));
        }

        #[test]
        fn normalized_pointer_endpoints_stay_inside_primary_display() {
            assert_eq!(normalized_pixel(0, 1920), 0);
            assert_eq!(normalized_pixel(u16::MAX, 1920), 1919);
            assert_eq!(normalized_pixel(32_768, 1920), 960);
        }

        #[test]
        fn keyboard_mapping_preserves_positions_and_modifier_sides() {
            assert_eq!(evdev_key(16), Some(NativeKey::Scan(0x10)));
            assert_eq!(evdev_key(29), Some(NativeKey::Scan(0x1d)));
            assert_eq!(evdev_key(97), Some(NativeKey::Virtual(Key::Other(0xa3))));
            assert_eq!(evdev_key(42), Some(NativeKey::Scan(0x2a)));
            assert_eq!(evdev_key(54), Some(NativeKey::Scan(0x36)));
            assert_eq!(evdev_key(86), Some(NativeKey::Scan(0x56)));
            assert!(evdev_key(u16::MAX).is_none());
        }

        #[test]
        fn keypad_identity_preserves_explicit_enter_extension() {
            assert_eq!(evdev_key(71), Some(NativeKey::Virtual(Key::Other(0x67))));
            assert_eq!(evdev_key(102), Some(NativeKey::Virtual(Key::Other(0x24))));
            assert_eq!(evdev_key(28), Some(NativeKey::Scan(0x001c)));
            assert_eq!(evdev_key(96), Some(NativeKey::Scan(0xe01c)));
            assert!(evdev_key(119).is_none()); // Pause: multi-byte sequence is not guessed.
        }
    }
}

#[cfg(target_os = "windows")]
pub use platform::{COMMITTED_TEXT_UNAVAILABLE, WindowsInput};
