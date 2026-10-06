mod ui;

fn main() -> iced::Result {
    iced::application(ui::boot, ui::update, ui::view)
        .title("CenteralSync")
        .theme(ui::theme)
        .subscription(ui::subscription)
        .font(include_bytes!("../../centeral/assets/SpaceGrotesk.ttf").as_slice())
        .default_font(iced::Font::with_name("Space Grotesk"))
        .window(iced::window::Settings {
            size: iced::Size::new(1180.0, 760.0),
            min_size: Some(iced::Size::new(560.0, 480.0)),
            ..Default::default()
        })
        .run()
}
