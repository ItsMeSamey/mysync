mod cli;
mod shell;
mod ui;

fn main() -> std::process::ExitCode {
    match cli::command() {
        Some(command) => match cli::run(command) {
            Ok(()) => std::process::ExitCode::SUCCESS,
            Err(error) => {
                eprintln!("centeralssh: {error}");
                std::process::ExitCode::FAILURE
            }
        },
        None => match run_gui() {
            Ok(()) => std::process::ExitCode::SUCCESS,
            Err(error) => {
                eprintln!("centeralssh: {error}");
                std::process::ExitCode::FAILURE
            }
        },
    }
}

fn run_gui() -> iced::Result {
    iced::application(ui::boot, ui::update, ui::view)
        .theme(ui::theme)
        .subscription(ui::subscription)
        .scale_factor(|_| 1.5)
        .font(include_bytes!("../../centeral/assets/SpaceGrotesk.ttf").as_slice())
        .default_font(iced::Font::with_name("Space Grotesk"))
        .window(iced::window::Settings {
            size: iced::Size::new(1080.0, 760.0),
            min_size: Some(iced::Size::new(520.0, 480.0)),
            ..Default::default()
        })
        .run()
}
