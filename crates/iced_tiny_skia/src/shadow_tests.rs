use crate::{Layer, Renderer, core, graphics};
use core::{
    Border, Color, Font, Pixels, Rectangle, Renderer as _, Shadow, Size,
    Vector, renderer::Quad,
};

const WIDTH: u32 = 192;
const HEIGHT: u32 = 128;

fn scene(card: Option<Quad>, caret: Option<(Rectangle, Color)>) -> Renderer {
    let mut renderer = Renderer::new(Font::DEFAULT, Pixels(16.0));
    renderer
        .reset(Rectangle::with_size(Size::new(WIDTH as f32, HEIGHT as f32)));
    if let Some(card) = card {
        renderer.fill_quad(card, Color::WHITE);
    }
    if let Some((bounds, color)) = caret {
        renderer.fill_quad(
            Quad {
                bounds,
                ..Quad::default()
            },
            color,
        );
    }
    renderer
}

fn card() -> Quad {
    Quad {
        bounds: Rectangle {
            x: 32.0,
            y: 28.0,
            width: 100.0,
            height: 56.0,
        },
        border: Border {
            radius: 8.0.into(),
            ..Border::default()
        },
        shadow: Shadow {
            color: Color::from_rgba(0.0, 0.0, 0.0, 0.24),
            offset: Vector::new(6.0, 8.0),
            blur_radius: 12.0,
        },
        ..Quad::default()
    }
}

fn compare(
    name: &str,
    mut previous: Renderer,
    mut current: Renderer,
    explicit_damage: Option<Vec<Rectangle>>,
) -> usize {
    let viewport =
        graphics::Viewport::with_physical_size(Size::new(WIDTH, HEIGHT), 1.0);
    let bounds = Rectangle::with_size(viewport.logical_size());
    let background = Color::from_rgb(0.95, 0.96, 0.98);
    let mut retained = tiny_skia::Pixmap::new(WIDTH, HEIGHT).unwrap();
    let mut expected = tiny_skia::Pixmap::new(WIDTH, HEIGHT).unwrap();
    let mut mask = tiny_skia::Mask::new(WIDTH, HEIGHT).unwrap();
    previous.draw(
        &mut retained.as_mut(),
        &mut mask,
        &viewport,
        &[bounds],
        background,
    );
    let previous_layers = previous.layers().to_vec();
    let current_layers = current.layers().to_vec();
    let damage = explicit_damage.unwrap_or_else(|| {
        graphics::damage::diff(
            &previous_layers,
            &current_layers,
            |layer| vec![layer.bounds],
            Layer::damage,
        )
    });
    let damage = graphics::damage::group(damage, bounds);
    current.draw(
        &mut retained.as_mut(),
        &mut mask,
        &viewport,
        &damage,
        background,
    );
    current.draw(
        &mut expected.as_mut(),
        &mut mask,
        &viewport,
        &[bounds],
        background,
    );
    let mismatches = retained
        .pixels()
        .iter()
        .zip(expected.pixels())
        .filter(|(a, b)| a != b)
        .count();
    println!(
        "{{\"case\":\"{name}\",\"damage_regions\":{},\"different_pixels\":{mismatches}}}",
        damage.len()
    );
    mismatches
}

#[test]
fn incremental_shadow_damage_matches_full_frame() {
    let caret = Rectangle {
        x: 60.0,
        y: 48.0,
        width: 3.0,
        height: 16.0,
    };
    let shadow_strip = Rectangle {
        x: 134.0,
        y: 52.0,
        width: 5.0,
        height: 8.0,
    };
    let mut no_shadow = card();
    no_shadow.shadow = Shadow::default();
    let mut moved = card();
    moved.bounds.x += 8.0;
    let mut changed_shadow = card();
    changed_shadow.shadow.offset = Vector::new(-8.0, 4.0);
    changed_shadow.shadow.blur_radius = 20.0;
    let cases = [
        (
            "control_no_shadow",
            scene(Some(no_shadow), Some((caret, Color::BLACK))),
            scene(
                Some(no_shadow),
                Some((caret, Color::from_rgb(1.0, 0.0, 0.0))),
            ),
            None,
        ),
        (
            "interior_caret_change",
            scene(Some(card()), Some((caret, Color::BLACK))),
            scene(Some(card()), Some((caret, Color::from_rgb(1.0, 0.0, 0.0)))),
            None,
        ),
        (
            "card_removed",
            scene(Some(card()), None),
            scene(None, None),
            None,
        ),
        (
            "card_moved",
            scene(Some(card()), None),
            scene(Some(moved), None),
            None,
        ),
        (
            "shadow_changed",
            scene(Some(card()), None),
            scene(Some(changed_shadow), None),
            None,
        ),
        (
            "shadow_only_repaint",
            scene(Some(card()), None),
            scene(Some(card()), None),
            Some(vec![shadow_strip]),
        ),
    ];
    let mut failures = 0;
    for (name, previous, current, explicit_damage) in cases {
        failures +=
            usize::from(compare(name, previous, current, explicit_damage) != 0);
    }
    println!("{{\"total\":6,\"failures\":{failures}}}");
    assert_eq!(failures, 0, "All shadow rendering cases must match");
}
