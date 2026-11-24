#![forbid(unsafe_code)]
#![cfg_attr(
    all(target_os = "windows", not(debug_assertions)),
    windows_subsystem = "windows"
)]

//! Centeral — P2P account creation, entry sync, and sharing over HyperDHT.
//!
//! Stack: Iced (GUI) + peeroxide (HyperDHT) + hypercore (syncable logs).

// Normal builds, including feature-enabled ones, exclude native fixture code.
// The example root forwards only these same two fixture items without cfg(test).
macro_rules! native_retry_fixture_item {
    ($item:item) => {
        #[cfg(test)]
        $item
    };
}

mod app;
mod desktop_application;
mod startup;
use desktop_application::application;

fn software_rendering_requested(
    args: impl Iterator<Item = std::ffi::OsString>,
) -> Result<bool, &'static str> {
    let args: Vec<_> = args.collect();
    if !args.iter().any(|arg| arg == "--software-rendering") {
        return Ok(false);
    }
    if args.len() != 1 {
        return Err(
            "--software-rendering must be used alone; it cannot be combined with diagnostics or other arguments.",
        );
    }
    Ok(true)
}

fn graphics_diagnostics_requested(mut args: impl Iterator<Item = std::ffi::OsString>) -> bool {
    args.next().as_deref() == Some(std::ffi::OsStr::new("--diagnose-own-graphics"))
        && args.next().is_none()
}

fn welcome_offscreen_requested(mut args: impl Iterator<Item = std::ffi::OsString>) -> bool {
    cfg!(target_os = "linux")
        && args.next().as_deref() == Some(std::ffi::OsStr::new("--diagnose-own-welcome-offscreen"))
        && args.next().is_none()
}

fn welcome_surface_requested(mut args: impl Iterator<Item = std::ffi::OsString>) -> bool {
    cfg!(target_os = "linux")
        && args.next().as_deref() == Some(std::ffi::OsStr::new("--diagnose-own-welcome-surface"))
        && args.next().is_none()
}

fn wayland_software_default_requested(
    diagnostics_requested: bool,
    iced_backend: Option<&std::ffi::OsStr>,
    wgpu_backend: Option<&std::ffi::OsStr>,
) -> bool {
    cfg!(target_os = "linux")
        && !diagnostics_requested
        && iced_backend.is_none()
        && wgpu_backend.is_none()
}

fn main() -> iced::Result {
    let software_rendering = match software_rendering_requested(std::env::args_os().skip(1)) {
        Ok(requested) => requested,
        Err(message) => {
            eprintln!("{message}");
            std::process::exit(2);
        }
    };
    if software_rendering {
        return iced_winit::run_with_software_renderer(application()).map_err(|error| {
            eprintln!("Software rendering failed: {error}. No other renderer was tried.");
            error.into()
        });
    };

    // Diagnostics remain explicit and keep their existing GPU observation path.
    // Ordinary startup selects its compatibility renderer below.
    let welcome_offscreen = welcome_offscreen_requested(std::env::args_os().skip(1));
    if welcome_offscreen {
        startup::OWN_WELCOME_OFFSCREEN.store(true, std::sync::atomic::Ordering::Release);
    }
    let welcome_surface = welcome_surface_requested(std::env::args_os().skip(1));
    if welcome_surface {
        startup::OWN_WELCOME_SURFACE.store(true, std::sync::atomic::Ordering::Release);
    }
    let diagnostics_requested = welcome_offscreen
        || welcome_surface
        || graphics_diagnostics_requested(std::env::args_os().skip(1));
    let _diagnostics = diagnostics_requested
        .then(iced_winit::graphics_diagnostics::enable)
        .flatten();
    let iced_backend = std::env::var_os("ICED_BACKEND");
    let wgpu_backend = std::env::var_os("WGPU_BACKEND");
    if wayland_software_default_requested(
        diagnostics_requested,
        iced_backend.as_deref(),
        wgpu_backend.as_deref(),
    ) {
        return iced_winit::run_with_software_renderer_on_linux_wayland(application())
            .map_err(Into::into);
    }
    application().run()
}

#[cfg(test)]
mod tests {
    #[test]
    fn wayland_default_preserves_explicit_backends_and_diagnostics() {
        use std::ffi::OsStr;
        assert_eq!(
            super::wayland_software_default_requested(false, None, None),
            cfg!(target_os = "linux")
        );
        assert!(!super::wayland_software_default_requested(true, None, None));
        for backend in ["", "wgpu", "tiny-skia", "vulkan", "unrecognized"] {
            assert!(!super::wayland_software_default_requested(
                false,
                Some(OsStr::new(backend)),
                None
            ));
            assert!(!super::wayland_software_default_requested(
                false,
                None,
                Some(OsStr::new(backend))
            ));
        }
        #[cfg(unix)]
        {
            use std::os::unix::ffi::OsStrExt;
            let backend = OsStr::from_bytes(&[0xff]);
            assert!(!super::wayland_software_default_requested(
                false,
                Some(backend),
                None
            ));
            assert!(!super::wayland_software_default_requested(
                false,
                None,
                Some(backend)
            ));
        }
    }

    #[test]
    fn software_rendering_is_explicit_and_excludes_every_other_argument() {
        for args in [
            vec![],
            vec!["--diagnose-own-graphics"],
            vec!["--software-rendering=true"],
        ] {
            assert_eq!(
                super::software_rendering_requested(args.into_iter().map(Into::into)),
                Ok(false)
            );
        }
        assert_eq!(
            super::software_rendering_requested(["--software-rendering".into()].into_iter()),
            Ok(true)
        );
        for other in [
            "--diagnose-own-graphics",
            "--diagnose-own-welcome-surface",
            "--diagnose-own-welcome-offscreen",
            "--software-rendering",
            "other",
        ] {
            for args in [
                ["--software-rendering", other],
                [other, "--software-rendering"],
            ] {
                assert!(
                    super::software_rendering_requested(args.into_iter().map(Into::into)).is_err()
                );
            }
        }
    }

    #[test]
    fn welcome_surface_requires_exact_sole_linux_argument() {
        for args in [
            vec![],
            vec!["--diagnose-own-welcome-surface=true"],
            vec!["--diagnose-own-welcome-offscreen"],
            vec!["--diagnose-own-welcome-surface", "other"],
        ] {
            assert!(!super::welcome_surface_requested(
                args.into_iter().map(std::ffi::OsString::from)
            ));
        }
        assert_eq!(
            super::welcome_surface_requested(
                [std::ffi::OsString::from("--diagnose-own-welcome-surface")].into_iter()
            ),
            cfg!(target_os = "linux")
        );
    }

    #[test]
    fn welcome_offscreen_requires_exact_sole_linux_argument() {
        for args in [
            vec![],
            vec!["--diagnose-own-graphics"],
            vec!["--diagnose-own-welcome-offscreen=true"],
            vec!["--diagnose-own-welcome-offscreen", "other"],
            vec!["other", "--diagnose-own-welcome-offscreen"],
        ] {
            assert!(!super::welcome_offscreen_requested(
                args.into_iter().map(std::ffi::OsString::from)
            ));
        }
        assert_eq!(
            super::welcome_offscreen_requested(
                [std::ffi::OsString::from("--diagnose-own-welcome-offscreen")].into_iter()
            ),
            cfg!(target_os = "linux")
        );
    }

    #[test]
    fn graphics_diagnostics_requires_exact_sole_argument() {
        for args in [
            vec![],
            vec!["--diagnose-own-graphics=true"],
            vec!["--diagnose-own-graphics", "other"],
            vec!["other", "--diagnose-own-graphics"],
            vec!["--", "--diagnose-own-graphics"],
        ] {
            assert!(!super::graphics_diagnostics_requested(
                args.into_iter().map(std::ffi::OsString::from)
            ));
        }
        assert!(super::graphics_diagnostics_requested(
            [std::ffi::OsString::from("--diagnose-own-graphics")].into_iter()
        ));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn linux_window_uses_product_application_id() {
        let settings = iced::Program::window(&super::application()).unwrap();
        assert_eq!(
            settings.platform_specific.application_id,
            "com.smallthingz.centeral"
        );
    }

    #[test]
    fn window_close_waits_for_sensitive_clipboard_cleanup() {
        let settings = iced::Program::window(&super::application()).unwrap();
        assert!(!settings.exit_on_close_request);
        assert_eq!(settings.min_size, Some(iced::Size::new(520.0, 480.0)));
    }
}
