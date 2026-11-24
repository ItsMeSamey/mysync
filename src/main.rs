mod cli;
mod shell;
mod startup;
mod ui;

fn main() -> std::process::ExitCode {
    match cli::command() {
        Some(command) => match cli::run(command) {
            Ok(code) => code,
            Err(error) => {
                eprintln!("centeralssh: {error}");
                std::process::ExitCode::FAILURE
            }
        },
        None => {
            // Detach only this GUI process; CLI commands retain their inherited console.
            #[cfg(windows)]
            if let Err(error) = winsafe::FreeConsole() {
                eprintln!("centeralssh: could not detach the desktop console: {error}");
                return std::process::ExitCode::FAILURE;
            }
            match run_gui() {
                Ok(()) => std::process::ExitCode::SUCCESS,
                Err(error) => {
                    eprintln!("centeralssh: {error}");
                    std::process::ExitCode::FAILURE
                }
            }
        }
    }
}

fn run_gui() -> iced::Result {
    application().run()
}

fn application() -> iced::Application<
    impl iced::Program<State = startup::State, Message = startup::Message, Theme = iced::Theme>,
> {
    iced::application(startup::boot, startup::update, startup::view)
        .title(startup::title)
        .theme(startup::theme)
        .subscription(startup::subscription)
        .default_font(iced::Font::with_name("Space Grotesk"))
        .window(iced::window::Settings {
            size: iced::Size::new(1080.0, 720.0),
            min_size: Some(iced::Size::new(520.0, 480.0)),
            exit_on_close_request: false,
            #[cfg(target_os = "linux")]
            platform_specific: iced::window::settings::PlatformSpecific {
                application_id: centeralssh_core::APP_ID.to_owned(),
                ..Default::default()
            },
            ..Default::default()
        })
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    #[test]
    fn linux_gui_window_uses_variant_application_id() {
        let application = super::application();
        let settings = iced::Program::window(&application).expect("GUI window settings");
        let expected_id = if cfg!(feature = "qa-app-id") {
            "com.smallthingz.centeralssh.qa"
        } else {
            "com.smallthingz.centeralssh"
        };

        assert_eq!(settings.size, iced::Size::new(1080.0, 720.0));
        assert_eq!(settings.min_size, Some(iced::Size::new(520.0, 480.0)));
        assert!(!settings.exit_on_close_request);
        assert!(!settings.platform_specific.override_redirect);
        assert_eq!(settings.platform_specific.application_id, expected_id);
    }
}
