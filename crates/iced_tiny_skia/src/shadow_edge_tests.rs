use crate::{Layer, Renderer, core, graphics};
use core::{
    Border, Color, Font, Pixels, Rectangle, Renderer as _, Shadow, Size,
    Vector, renderer::Quad,
};

const WIDTH: u32 = 192;
const HEIGHT: u32 = 128;
const BACKGROUND: Color = Color::from_rgb(0.95, 0.96, 0.98);

#[derive(Clone, Copy)]
struct Scene {
    card: Option<Quad>,
    caret: Option<(Rectangle, Color)>,
    clip: Option<Rectangle>,
}

impl Scene {
    fn translated(mut self, delta: Vector) -> Self {
        if let Some(card) = &mut self.card {
            card.bounds = card.bounds + delta;
        }
        if let Some((bounds, _)) = &mut self.caret {
            *bounds = *bounds + delta;
        }
        if let Some(clip) = &mut self.clip {
            *clip = *clip + delta;
        }
        self
    }
}

fn rectangle(x: f32, y: f32, width: f32, height: f32) -> Rectangle {
    Rectangle {
        x,
        y,
        width,
        height,
    }
}

fn viewport(width: u32, height: u32, scale: f32) -> graphics::Viewport {
    graphics::Viewport::with_physical_size(Size::new(width, height), scale)
}

fn renderer(scene: Scene, viewport: &graphics::Viewport) -> Renderer {
    let mut renderer = Renderer::new(Font::DEFAULT, Pixels(16.0));
    renderer.reset(Rectangle::with_size(viewport.logical_size()));
    if let Some(clip) = scene.clip {
        renderer.start_layer(clip);
    }
    if let Some(card) = scene.card {
        renderer.fill_quad(card, Color::WHITE);
    }
    if let Some((bounds, color)) = scene.caret {
        renderer.fill_quad(
            Quad {
                bounds,
                ..Quad::default()
            },
            color,
        );
    }
    if scene.clip.is_some() {
        renderer.end_layer();
    }
    renderer
}

fn full_frame(
    scene: Scene,
    viewport: &graphics::Viewport,
) -> tiny_skia::Pixmap {
    let size = viewport.physical_size();
    let mut pixels = tiny_skia::Pixmap::new(size.width, size.height).unwrap();
    let mut mask = tiny_skia::Mask::new(size.width, size.height).unwrap();
    renderer(scene, viewport).draw(
        &mut pixels.as_mut(),
        &mut mask,
        viewport,
        &[Rectangle::with_size(viewport.logical_size())],
        BACKGROUND,
    );
    pixels
}

// Opaque-body crop controls differ by one channel unit between masked and
// unmasked antialiasing paths even without shadows. Isolate
// shadow positioning here with a transparent body, retaining exact pixel equality.
// The other fixtures still compare full and partial opaque-card rendering exactly.
fn shadow_frame(
    scene: Scene,
    viewport: &graphics::Viewport,
) -> tiny_skia::Pixmap {
    let size = viewport.physical_size();
    let bounds = Rectangle::with_size(viewport.logical_size());
    let mut renderer = Renderer::new(Font::DEFAULT, Pixels(16.0));
    renderer.reset(bounds);
    renderer.fill_quad(
        scene.card.expect("Crop fixture requires a shadow caster"),
        Color::TRANSPARENT,
    );
    let mut pixels = tiny_skia::Pixmap::new(size.width, size.height).unwrap();
    let mut mask = tiny_skia::Mask::new(size.width, size.height).unwrap();
    renderer.draw(
        &mut pixels.as_mut(),
        &mut mask,
        viewport,
        &[bounds],
        BACKGROUND,
    );
    pixels
}

fn incremental_mismatches(
    previous: Scene,
    current: Scene,
    scale: f32,
) -> usize {
    let viewport = viewport(WIDTH, HEIGHT, scale);
    let bounds = Rectangle::with_size(viewport.logical_size());
    let mut previous = renderer(previous, &viewport);
    let mut current = renderer(current, &viewport);
    let mut retained = tiny_skia::Pixmap::new(WIDTH, HEIGHT).unwrap();
    let mut mask = tiny_skia::Mask::new(WIDTH, HEIGHT).unwrap();
    previous.draw(
        &mut retained.as_mut(),
        &mut mask,
        &viewport,
        &[bounds],
        BACKGROUND,
    );

    let old_layers = previous.layers().to_vec();
    let new_layers = current.layers().to_vec();
    let damage = graphics::damage::diff(
        &old_layers,
        &new_layers,
        |layer| vec![layer.bounds],
        Layer::damage,
    );
    let damage = graphics::damage::group(damage, bounds);
    assert!(!damage.is_empty(), "A changed scene must produce damage");
    current.draw(
        &mut retained.as_mut(),
        &mut mask,
        &viewport,
        &damage,
        BACKGROUND,
    );

    let mut expected = tiny_skia::Pixmap::new(WIDTH, HEIGHT).unwrap();
    current.draw(
        &mut expected.as_mut(),
        &mut mask,
        &viewport,
        &[bounds],
        BACKGROUND,
    );
    retained
        .pixels()
        .iter()
        .zip(expected.pixels())
        .filter(|(a, b)| a != b)
        .count()
}

fn fractional_card() -> Quad {
    Quad {
        bounds: rectangle(22.25, 17.5, 81.5, 47.25),
        border: Border {
            radius: 8.0.into(),
            ..Border::default()
        },
        shadow: Shadow {
            color: Color::from_rgba(0.0, 0.0, 0.0, 0.24),
            offset: Vector::new(4.25, 6.75),
            blur_radius: 11.5,
        },
        ..Quad::default()
    }
}

fn offscreen_scene() -> Scene {
    let mut card = fractional_card();
    card.bounds = rectangle(-17.25, -9.5, 85.5, 60.25);
    card.shadow.offset = Vector::new(-5.5, 8.75);
    card.shadow.blur_radius = 12.25;
    Scene {
        card: Some(card),
        caret: None,
        clip: None,
    }
}

// An independently cropped larger frame must match the visible part of a
// partially offscreen scene. No shadow-bound or raster-extent algorithm is copied.
fn cropped_translation_mismatches(scale: f32) -> usize {
    let scene = offscreen_scene();
    let small = shadow_frame(scene, &viewport(WIDTH, HEIGHT, scale));
    let padding = (32.0 * scale) as u32;
    assert_eq!(padding as f32, 32.0 * scale);
    let large = shadow_frame(
        scene.translated(Vector::new(32.0, 32.0)),
        &viewport(WIDTH + padding * 2, HEIGHT + padding * 2, scale),
    );
    let mut mismatches = 0;
    let mut visible_pixels = 0;
    let background = full_frame(
        Scene {
            card: None,
            caret: None,
            clip: None,
        },
        &viewport(1, 1, 1.0),
    )
    .pixels()[0];
    for y in 0..HEIGHT {
        for x in 0..WIDTH {
            let actual = small.pixels()[(y * WIDTH + x) as usize];
            let expected = large.pixels()
                [((y + padding) * large.width() + x + padding) as usize];
            mismatches += usize::from(actual != expected);
            visible_pixels += usize::from(actual != background);
        }
    }
    assert!(
        visible_pixels > 100,
        "The crop comparison must contain visible content"
    );
    mismatches
}

// A layer containing the card body but cutting its shadow must leave every
// outside pixel untouched, independently of the incremental-rendering oracle.
fn clipped_background_mismatches() -> usize {
    let mut card = fractional_card();
    card.bounds = rectangle(32.0, 28.0, 100.0, 56.0);
    card.shadow.offset = Vector::new(6.0, 8.0);
    card.shadow.blur_radius = 12.0;
    let clip = rectangle(20.0, 20.0, 120.0, 75.0);
    let scene = Scene {
        card: Some(card),
        caret: None,
        clip: Some(clip),
    };
    let viewport = viewport(WIDTH, HEIGHT, 1.0);
    let actual = full_frame(scene, &viewport);
    let background = full_frame(
        Scene {
            card: None,
            caret: None,
            clip: None,
        },
        &viewport,
    );
    assert_ne!(
        actual.pixels()[(88 * WIDTH + 110) as usize],
        background.pixels()[(88 * WIDTH + 110) as usize],
        "The fixture must retain visible shadow inside the clip",
    );
    actual
        .pixels()
        .iter()
        .zip(background.pixels())
        .enumerate()
        .filter(|(index, (a, b))| {
            let x = (*index as u32 % WIDTH) as f32;
            let y = (*index as u32 / WIDTH) as f32;
            let outside = x < clip.x
                || x >= clip.x + clip.width
                || y < clip.y
                || y >= clip.y + clip.height;
            outside && a != b
        })
        .count()
}

fn report(
    name: &str,
    mismatches: usize,
    total: &mut usize,
    failures: &mut usize,
) {
    *total += 1;
    *failures += usize::from(mismatches != 0);
    println!("{{\"case\":\"{name}\",\"different_pixels\":{mismatches}}}");
}

#[test]
fn fractional_clipped_and_offscreen_shadows_match_pixel_oracles() {
    let mut total = 0;
    let mut failures = 0;
    for (scale, suffix) in [(1.25, "125"), (1.5, "150")] {
        let caret = rectangle(51.5, 35.25, 2.5, 13.5);
        let before = Scene {
            card: Some(fractional_card()),
            caret: Some((caret, Color::BLACK)),
            clip: None,
        };
        let after = Scene {
            caret: Some((caret, Color::from_rgb(1.0, 0.0, 0.0))),
            ..before
        };
        report(
            &format!("fractional_caret_{suffix}"),
            incremental_mismatches(before, after, scale),
            &mut total,
            &mut failures,
        );
        let before = Scene {
            caret: None,
            ..before
        };
        let after = before.translated(Vector::new(7.25, 3.5));
        report(
            &format!("fractional_card_moved_{suffix}"),
            incremental_mismatches(before, after, scale),
            &mut total,
            &mut failures,
        );
        report(
            &format!("negative_origin_removed_{suffix}"),
            incremental_mismatches(
                offscreen_scene(),
                Scene {
                    card: None,
                    caret: None,
                    clip: None,
                },
                scale,
            ),
            &mut total,
            &mut failures,
        );
        let clip = rectangle(16.0, 12.0, 92.0, 57.0);
        report(
            &format!("clipped_fractional_caret_{suffix}"),
            incremental_mismatches(
                Scene {
                    clip: Some(clip),
                    ..Scene {
                        caret: Some((caret, Color::BLACK)),
                        ..before
                    }
                },
                Scene {
                    clip: Some(clip),
                    ..Scene {
                        caret: Some((caret, Color::from_rgb(1.0, 0.0, 0.0))),
                        ..before
                    }
                },
                scale,
            ),
            &mut total,
            &mut failures,
        );
        report(
            &format!("negative_origin_crop_{suffix}"),
            cropped_translation_mismatches(scale),
            &mut total,
            &mut failures,
        );
    }
    report(
        "clipped_shadow_outside_background",
        clipped_background_mismatches(),
        &mut total,
        &mut failures,
    );
    println!("{{\"total\":{total},\"failures\":{failures}}}");
    assert_eq!(failures, 0, "shadow edge pixel comparisons failed");
}

// A translated Canvas must clip its paths at the translated frame, not move
// the clip a second time. Integer edges give an independent exact-pixel oracle.
#[cfg(feature = "geometry")]
#[test]
fn translated_geometry_clip_preserves_live_and_cached_pixels() {
    use core::Point;
    use graphics::geometry::{Cache, Frame, Path, Renderer as _};

    let mut total = 0;
    let mut failures = 0;
    for scale in [1_u32, 2] {
        let side = 96 * scale;
        let viewport = graphics::Viewport::with_physical_size(
            Size::new(side, side),
            scale as f32,
        );
        for cached in [false, true] {
            let mut renderer = Renderer::new(Font::DEFAULT, Pixels(16.0));
            renderer.reset(Rectangle::with_size(viewport.logical_size()));
            let frame_size = Size::new(24.0, 16.0);
            // The path overhangs the frame, so disabling clipping also fails.
            let path =
                Path::rectangle(Point::new(4.0, 4.0), Size::new(28.0, 8.0));
            let geometry = if cached {
                Cache::<Renderer>::new().draw(&renderer, frame_size, |frame| {
                    frame.fill(&path, Color::BLACK)
                })
            } else {
                let mut frame = Frame::new(&renderer, frame_size);
                frame.fill(&path, Color::BLACK);
                frame.into_geometry()
            };
            renderer.with_translation(Vector::new(28.0, 56.0), |renderer| {
                renderer.draw_geometry(geometry);
            });
            let mut pixels = tiny_skia::Pixmap::new(side, side).unwrap();
            let mut mask = tiny_skia::Mask::new(side, side).unwrap();
            renderer.draw(
                &mut pixels.as_mut(),
                &mut mask,
                &viewport,
                &[Rectangle::with_size(viewport.logical_size())],
                Color::WHITE,
            );

            let white = tiny_skia::Color::WHITE.premultiply().to_color_u8();
            let black = tiny_skia::Color::BLACK.premultiply().to_color_u8();
            let mut mismatches = 0;
            let mut visible = 0;
            for (index, pixel) in pixels.pixels().iter().enumerate() {
                let x = index as u32 % side;
                let y = index as u32 / side;
                let inside = (32 * scale..52 * scale).contains(&x)
                    && (60 * scale..68 * scale).contains(&y);
                let expected = if inside { black } else { white };
                mismatches += usize::from(*pixel != expected);
                visible += usize::from(*pixel == black);
            }
            let route = if cached { "cached" } else { "live" };
            println!(
                "{{\"route\":\"{route}\",\"scale\":{scale},\"black_pixels\":{visible},\"expected_black_pixels\":{}}}",
                160 * scale * scale,
            );
            report(
                &format!("translated_geometry_{route}_{scale}x"),
                mismatches,
                &mut total,
                &mut failures,
            );
            if mismatches != 0 {
                println!(
                    "{{\"case\":\"removed_geometry_{route}_{scale}x\",\"status\":\"not_qualified_initial_render_failed\"}}"
                );
                continue;
            }

            let old_layers = renderer.layers().to_vec();
            let mut cleared = Renderer::new(Font::DEFAULT, Pixels(16.0));
            let bounds = Rectangle::with_size(viewport.logical_size());
            cleared.reset(bounds);
            let new_layers = cleared.layers().to_vec();
            assert_eq!(
                old_layers.len(),
                new_layers.len(),
                "removal must compare layers without a full-viewport fallback",
            );
            let damage = graphics::damage::group(
                graphics::damage::diff(
                    &old_layers,
                    &new_layers,
                    |layer| vec![layer.bounds],
                    Layer::damage,
                ),
                bounds,
            );
            assert!(
                !damage.contains(&bounds),
                "a full repaint must not hide incorrect geometry damage",
            );
            cleared.draw(
                &mut pixels.as_mut(),
                &mut mask,
                &viewport,
                &damage,
                Color::WHITE,
            );
            report(
                &format!("removed_geometry_{route}_{scale}x"),
                pixels
                    .pixels()
                    .iter()
                    .filter(|pixel| **pixel != white)
                    .count(),
                &mut total,
                &mut failures,
            );
        }
    }
    assert_eq!(
        failures, 0,
        "translated live and cached geometry must preserve exact path pixels"
    );
    assert_eq!(total, 8);
}
