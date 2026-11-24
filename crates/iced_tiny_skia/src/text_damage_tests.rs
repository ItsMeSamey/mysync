use crate::{Layer, Renderer, core, graphics, text};
use core::text::{LineHeight, Paragraph as _, Renderer as _, Text, Wrapping};
use core::{
    Color, Font, Pixels, Point, Rectangle, Renderer as _, Size, Transformation,
};
use graphics::text::Paragraph;
use std::borrow::Cow;
use std::sync::Once;

const WIDTH: u32 = 760;
const HEIGHT: u32 = 150;
const ACCOUNT: &str =
    "Account: 437a772297f093d901bd44a6cb78e4650b56f6bae54538ace974ab960b5f26bf";

fn paragraph(content: &str, size: f32) -> Paragraph {
    static FONT: Once = Once::new();
    FONT.call_once(|| {
        graphics::text::font_system().write().unwrap().load_font(
            Cow::Borrowed(include_bytes!("../../../assets/SpaceGrotesk.ttf")),
        );
    });
    Paragraph::with_text(Text {
        content,
        bounds: Size::new(700.0, 70.0),
        size: Pixels(size),
        line_height: LineHeight::default(),
        font: Font::with_name("Space Grotesk"),
        align_x: Default::default(),
        align_y: core::alignment::Vertical::Top,
        shaping: Default::default(),
        wrapping: Wrapping::default(),
    })
}

fn viewport(scale: f32) -> graphics::Viewport {
    graphics::Viewport::with_physical_size(
        Size::new(
            (WIDTH as f32 * scale) as u32,
            (HEIGHT as f32 * scale) as u32,
        ),
        scale,
    )
}

struct Scene {
    renderer: Renderer,
    entries: Vec<(Paragraph, Point)>,
}

impl Scene {
    fn new(entries: Vec<(Paragraph, Point)>, clip: Rectangle) -> Self {
        let mut renderer =
            Renderer::new(Font::with_name("Space Grotesk"), Pixels(16.0));
        renderer.reset(Rectangle::with_size(Size::new(
            WIDTH as f32,
            HEIGHT as f32,
        )));
        for (paragraph, position) in &entries {
            renderer.fill_paragraph(paragraph, *position, Color::BLACK, clip);
        }
        Self { renderer, entries }
    }

    fn full(&mut self, viewport: &graphics::Viewport) -> tiny_skia::Pixmap {
        let size = viewport.physical_size();
        let mut pixels =
            tiny_skia::Pixmap::new(size.width, size.height).unwrap();
        self.update(
            &mut pixels,
            viewport,
            &[Rectangle::with_size(viewport.logical_size())],
        );
        pixels
    }

    fn update(
        &mut self,
        pixels: &mut tiny_skia::Pixmap,
        viewport: &graphics::Viewport,
        damage: &[Rectangle],
    ) {
        let size = viewport.physical_size();
        let mut mask = tiny_skia::Mask::new(size.width, size.height).unwrap();
        self.renderer.draw(
            &mut pixels.as_mut(),
            &mut mask,
            viewport,
            damage,
            Color::WHITE,
        );
    }

    // Independent of Engine's paragraph culling/masking: preserve all valid ink.
    fn unclipped_ink(
        &self,
        viewport: &graphics::Viewport,
    ) -> tiny_skia::Pixmap {
        let size = viewport.physical_size();
        let mut pixels =
            tiny_skia::Pixmap::new(size.width, size.height).unwrap();
        pixels.fill(tiny_skia::Color::WHITE);
        let mut pipeline = text::Pipeline::new();
        for (paragraph, position) in &self.entries {
            pipeline.draw_paragraph(
                &paragraph.downgrade(),
                *position,
                Color::BLACK,
                &mut pixels.as_mut(),
                None,
                Transformation::scale(viewport.scale_factor()),
            );
        }
        pixels
    }
}

fn mask(
    viewport: &graphics::Viewport,
    rectangles: &[Rectangle],
) -> tiny_skia::Mask {
    let size = viewport.physical_size();
    let mut mask = tiny_skia::Mask::new(size.width, size.height).unwrap();
    for rectangle in rectangles {
        let r = *rectangle * viewport.scale_factor();
        if let Some(rect) =
            tiny_skia::Rect::from_xywh(r.x, r.y, r.width, r.height)
        {
            mask.fill_path(
                &tiny_skia::PathBuilder::from_rect(rect),
                tiny_skia::FillRule::Winding,
                false,
                tiny_skia::Transform::identity(),
            );
        }
    }
    mask
}

fn assert_update(
    before: &tiny_skia::Pixmap,
    actual: &tiny_skia::Pixmap,
    expected: &tiny_skia::Pixmap,
    clear: &tiny_skia::Mask,
) {
    let different = actual
        .pixels()
        .iter()
        .zip(expected.pixels())
        .filter(|(a, b)| a != b)
        .count();
    let escaped = before
        .pixels()
        .iter()
        .zip(actual.pixels())
        .zip(clear.data())
        .filter(|((a, b), mask)| **mask == 0 && a != b)
        .count();
    assert_eq!(different, 0, "partial redraw must equal fresh glyph ink");
    assert_eq!(escaped, 0, "drawing must not modify uncleared pixels");
}

#[test]
fn text_damage_clears_dropped_paragraphs_without_losing_ink() {
    for scale in [1.0, 1.25, 2.0] {
        let viewport = viewport(scale);
        let clip = Rectangle::with_size(viewport.logical_size());
        for offset in [0.0, 0.25, 0.5, 0.75] {
            let account = paragraph(ACCOUNT, 12.0);
            let mode = paragraph("Two-way", 14.0);
            let scene = |value: &str| {
                let value = paragraph(value, 14.0);
                let mode_x = 24.0 + offset + value.min_bounds().width + 36.0;
                Scene::new(
                    vec![
                        (
                            account.clone(),
                            Point::new(24.0 + offset, 20.0 + offset),
                        ),
                        (value, Point::new(24.0 + offset, 64.0 + offset)),
                        (mode.clone(), Point::new(mode_x, 64.0 + offset)),
                    ],
                    clip,
                )
            };
            let mut previous = scene("Just now");
            let mut pixels = previous.full(&viewport);
            assert!(pixels.data() == previous.unclipped_ink(&viewport).data());
            for value in ["34s ago", "1m ago", "Just now"] {
                let old_value = previous.entries[1].0.downgrade();
                previous.renderer.prepare(&viewport);
                let old_layers = previous.renderer.layers().to_vec();
                drop(previous);
                assert!(old_value.upgrade().is_none());
                let mut current = scene(value);
                current.renderer.prepare(&viewport);
                let damage = graphics::damage::group(
                    graphics::damage::diff(
                        &old_layers,
                        current.renderer.layers(),
                        |layer| vec![layer.bounds],
                        Layer::damage,
                    ),
                    clip,
                );
                assert!(!damage.is_empty());
                assert!(damage.iter().all(|bounds| *bounds != clip));
                let before = pixels.clone();
                current.update(&mut pixels, &viewport, &damage);
                let fresh = current.full(&viewport);
                assert!(
                    fresh.data() == current.unclipped_ink(&viewport).data(),
                    "full draw must preserve original glyph ink"
                );
                assert_update(
                    &before,
                    &pixels,
                    &fresh,
                    &mask(&viewport, &damage),
                );
                previous = current;
            }
        }
    }
}

#[test]
fn repeated_layout_damage_does_not_darken_overhanging_glyphs() {
    for scale in [1.0, 1.25, 2.0] {
        let viewport = viewport(scale);
        let clip = Rectangle::with_size(viewport.logical_size());
        for offset in [0.0, 0.25, 0.75] {
            for content in [ACCOUNT, "Just now", "34s ago", "1m ago"] {
                let paragraph = paragraph(
                    content,
                    if content == ACCOUNT { 12.0 } else { 14.0 },
                );
                let position = Point::new(24.0 + offset, 20.0 + offset);
                let damage = [Rectangle::new(position, paragraph.min_bounds())];
                let mut scene = Scene::new(vec![(paragraph, position)], clip);
                let fresh = scene.full(&viewport);
                assert!(fresh.data() == scene.unclipped_ink(&viewport).data());
                let mut pixels = fresh.clone();
                for _ in 0..3 {
                    let before = pixels.clone();
                    scene.update(&mut pixels, &viewport, &damage);
                    assert_update(
                        &before,
                        &pixels,
                        &fresh,
                        &mask(&viewport, &damage),
                    );
                }
            }
        }
    }
}

#[test]
fn fractional_clip_preserves_inside_ink_and_cuts_outside_ink() {
    let viewport = viewport(1.25);
    let paragraph = paragraph("Just now", 14.0);
    let position = Point::new(24.25, 20.25);
    let size = paragraph.min_bounds();
    let clip = Rectangle {
        x: position.x + 1.25,
        y: position.y + 2.0,
        width: size.width * 0.55,
        height: size.height * 0.7,
    };
    let mut scene = Scene::new(vec![(paragraph, position)], clip);
    let actual = scene.full(&viewport);
    let raw = scene.unclipped_ink(&viewport);
    let clip_mask = mask(&viewport, &[clip]);
    let white = tiny_skia::Color::WHITE.premultiply().to_color_u8();
    let mut visible = 0;
    let mut clipped = 0;
    for ((got, ink), mask) in actual
        .pixels()
        .iter()
        .zip(raw.pixels())
        .zip(clip_mask.data())
    {
        if *mask == 0 {
            assert_eq!(*got, white);
            clipped += usize::from(*ink != white);
        } else {
            assert_eq!(got, ink);
            visible += usize::from(*ink != white);
        }
    }
    assert!(
        visible > 0 && clipped > 0,
        "clip must cut actual glyph pixels"
    );
}

// Shift observed glyph pixels by an integer physical offset. This oracle never
// composes the renderer's group and viewport matrices.
fn shifted_text_pixels(
    source: &tiny_skia::Pixmap,
    dx: u32,
    dy: u32,
) -> tiny_skia::Pixmap {
    let mut shifted =
        tiny_skia::Pixmap::new(source.width(), source.height()).unwrap();
    shifted.fill(tiny_skia::Color::WHITE);
    let white = tiny_skia::Color::WHITE.premultiply().to_color_u8();
    let mut ink = 0;
    for (index, pixel) in source.pixels().iter().enumerate() {
        if *pixel == white {
            continue;
        }
        let x = index as u32 % source.width() + dx;
        let y = index as u32 / source.width() + dy;
        assert!(x < source.width() && y < source.height());
        shifted.pixels_mut()[(y * source.width() + x) as usize] = *pixel;
        ink += 1;
    }
    assert!(ink > 0, "the bundled font must produce visible glyph pixels");
    shifted
}

#[cfg(feature = "geometry")]
#[test]
fn translated_canvas_text_matches_scaled_pixel_shift_live_and_cached() {
    use core::Vector;
    use graphics::geometry::{Cache, Frame, Renderer as _};
    use std::cell::Cell;

    // Reuse the existing bundled-font setup; no system-selected fallback font.
    let _font = paragraph("Move", 24.0);
    for scale in [1.0, 2.0] {
        let viewport = viewport(scale);
        for cached in [false, true] {
            let cache = Cache::<Renderer>::new();
            let builds = Cell::new(0);
            let make_scene = |offset: Vector| {
                let mut renderer = Renderer::new(
                    Font::with_name("Space Grotesk"),
                    Pixels(16.0),
                );
                renderer.reset(Rectangle::with_size(viewport.logical_size()));
                let draw = |frame: &mut Frame<Renderer>| {
                    builds.set(builds.get() + 1);
                    frame.fill_text(graphics::geometry::Text {
                        content: "Move".to_owned(),
                        position: Point::new(12.0, 8.0),
                        max_width: 180.0,
                        color: Color::BLACK,
                        size: Pixels(24.0),
                        font: Font::with_name("Space Grotesk"),
                        ..Default::default()
                    });
                };
                let frame_size = Size::new(220.0, 60.0);
                let geometry = if cached {
                    cache.draw(&renderer, frame_size, draw)
                } else {
                    let mut frame = Frame::new(&renderer, frame_size);
                    draw(&mut frame);
                    frame.into_geometry()
                };
                renderer.with_translation(offset, |renderer| {
                    renderer.draw_geometry(geometry);
                });
                Scene { renderer, entries: Vec::new() }
            };

            let mut control = make_scene(Vector::new(0.0, 0.0));
            let source = control.full(&viewport);
            let expected = shifted_text_pixels(
                &source,
                (96.0 * scale) as u32,
                (40.0 * scale) as u32,
            );
            let mut translated = make_scene(Vector::new(96.0, 40.0));
            let actual = translated.full(&viewport);
            assert!(
                actual.data() == expected.data(),
                "Canvas text shift must scale with the viewport: cached={cached}, scale={scale}",
            );
            assert_eq!(
                builds.get(),
                if cached { 1 } else { 2 },
                "the cached route must reuse geometry built before translation",
            );
        }
    }
}

fn grouped_paragraph_scene(
    paragraph: &Paragraph,
    offset: core::Vector,
    cached: bool,
    clip: Rectangle,
) -> Scene {
    let mut scene = Scene::new(Vec::new(), clip);
    let (layer, _) = scene.renderer.layers.current_mut();
    let text = graphics::Text::Paragraph {
        paragraph: paragraph.downgrade(),
        position: Point::new(12.0, 8.0),
        color: Color::BLACK,
        clip_bounds: Rectangle::with_size(Size::new(220.0, 60.0)),
        transformation: Transformation::IDENTITY,
    };
    let transformation = Transformation::translate(offset.x, offset.y);
    if cached {
        layer.draw_text_cache(
            std::sync::Arc::from(vec![text]),
            clip,
            transformation,
        );
    } else {
        layer.draw_text_group(vec![text], clip, transformation);
    }
    scene.entries.push((paragraph.clone(), Point::new(12.0, 8.0)));
    scene
}

fn prepared_paragraph_bounds(renderer: &mut Renderer) -> crate::layer::TextBounds {
    let bounds: Vec<_> = renderer
        .layers()
        .iter()
        .flat_map(|layer| layer.text_bounds.borrow().clone())
        .collect();
    assert_eq!(bounds.len(), 1);
    assert!(bounds[0].ink.is_some() && bounds[0].visible.is_some());
    bounds[0]
}

#[test]
fn translated_grouped_paragraph_ink_and_removal_damage_scale_together() {
    use core::Vector;

    for scale in [1.0, 2.0] {
        let viewport = viewport(scale);
        let clip = Rectangle::with_size(viewport.logical_size());
        for cached in [false, true] {
            let paragraph = paragraph("Move", 24.0);
            let weak = paragraph.downgrade();
            let mut control = grouped_paragraph_scene(
                &paragraph, Vector::new(0.0, 0.0), cached, clip,
            );
            let source = control.full(&viewport);
            let before_bounds = prepared_paragraph_bounds(&mut control.renderer);
            let mut translated = grouped_paragraph_scene(
                &paragraph, Vector::new(96.0, 40.0), cached, clip,
            );
            let expected = shifted_text_pixels(
                &source, (96.0 * scale) as u32, (40.0 * scale) as u32,
            );
            let actual = translated.full(&viewport);
            let after_bounds =
                prepared_paragraph_bounds(&mut translated.renderer);
            let before_ink = before_bounds.ink.unwrap();
            let after_ink = after_bounds.ink.unwrap();
            assert_eq!(
                after_ink,
                Rectangle {
                    x: before_ink.x + 96.0 * scale,
                    y: before_ink.y + 40.0 * scale,
                    ..before_ink
                },
                "prepared physical ink must follow the independently shifted pixels",
            );
            let before_visible = before_bounds.visible.unwrap();
            assert_eq!(
                after_bounds.visible.unwrap(),
                Rectangle {
                    x: before_visible.x + 96.0,
                    y: before_visible.y + 40.0,
                    ..before_visible
                },
                "retained damage must stay in translated logical coordinates",
            );
            assert!(
                actual.data() == expected.data(),
                "grouped paragraph pixels must match the scaled shift: cached={cached}, scale={scale}",
            );

            // Direct text groups avoid empty cached primitive damage broadening
            // this check to the whole Canvas frame.
            let old_layers = translated.renderer.layers().to_vec();
            drop(control);
            drop(translated);
            drop(paragraph);
            assert!(weak.upgrade().is_none());
            let mut removed = Scene::new(Vec::new(), clip);
            removed.renderer.prepare(&viewport);
            assert_eq!(old_layers.len(), removed.renderer.layers().len());
            let damage = graphics::damage::group(
                graphics::damage::diff(
                    &old_layers,
                    removed.renderer.layers(),
                    |layer| vec![layer.bounds],
                    Layer::damage,
                ),
                clip,
            );
            assert!(!damage.is_empty());
            assert!(damage.iter().all(|bounds| *bounds != clip));
            let clear = mask(&viewport, &damage);
            let white = tiny_skia::Color::WHITE.premultiply().to_color_u8();
            assert!(
                expected.pixels().iter().zip(clear.data()).all(
                    |(pixel, coverage)| *pixel == white || *coverage != 0
                ),
                "removal damage must cover every correctly positioned ink pixel",
            );
            let mut pixels = expected.clone();
            removed.update(&mut pixels, &viewport, &damage);
            let fresh = removed.full(&viewport);
            assert_update(&expected, &pixels, &fresh, &clear);
        }
    }
}
