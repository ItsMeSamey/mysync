//! CPU pixels through the actual present/damage/draw path; no window or display.
//! Fresh full Renderer draws are the oracle, independent of retained buffer history.
use super::{BufferHistory, render_buffer};
use crate::Renderer;
use crate::core::{Color, Font, Pixels, Rectangle, Renderer as _, Size, renderer::Quad};
use crate::graphics::Viewport;

const WIDTH: u32 = 96;
const HEIGHT: u32 = 64;
const LIGHT: Color = Color::from_rgb(0.94, 0.96, 0.98);
const DARK: Color = Color::from_rgb(0.06, 0.10, 0.13);

fn scene(marker: Option<f32>) -> Renderer {
    let mut renderer = Renderer::new(Font::DEFAULT, Pixels(16.0));
    renderer.reset(Rectangle::with_size(Size::new(WIDTH as f32, HEIGHT as f32)));
    renderer.fill_quad(
        Quad {
            bounds: Rectangle {
                x: 8.0,
                y: 8.0,
                width: 32.0,
                height: 24.0,
            },
            ..Quad::default()
        },
        Color::from_rgb(0.2, 0.55, 0.6),
    );
    if let Some(x) = marker {
        renderer.fill_quad(
            Quad {
                bounds: Rectangle {
                    x,
                    y: 12.0,
                    width: 6.0,
                    height: 9.0,
                },
                ..Quad::default()
            },
            Color::from_rgba(0.9, 0.3, 0.1, 0.4),
        );
    }
    renderer
}

fn full_frame(viewport: &Viewport, background: Color, marker: Option<f32>) -> Vec<u32> {
    let size = viewport.physical_size();
    let mut pixels = vec![0; size.width as usize * size.height as usize];
    let mut mask = tiny_skia::Mask::new(size.width, size.height).expect("owned oracle mask");
    let mut renderer = scene(marker);
    renderer.draw(
        &mut tiny_skia::PixmapMut::from_bytes(
            bytemuck::cast_slice_mut(&mut pixels),
            size.width,
            size.height,
        )
        .expect("owned oracle pixels"),
        &mut mask,
        viewport,
        &[Rectangle::with_size(viewport.logical_size())],
        background,
    );
    pixels
}

struct Buffers {
    viewport: Viewport,
    mask: tiny_skia::Mask,
    history: BufferHistory,
    pixels: Vec<Vec<u32>>,
    last_presented: Vec<Option<usize>>,
    frame: usize,
}
impl Buffers {
    fn new(count: usize, scale: u32) -> Self {
        let width = WIDTH * scale;
        let height = HEIGHT * scale;
        Self {
            viewport: Viewport::with_physical_size(Size::new(width, height), scale as f32),
            mask: tiny_skia::Mask::new(width, height).expect("owned buffer mask"),
            history: BufferHistory::default(),
            pixels: vec![vec![0x0102_0304; width as usize * height as usize]; count],
            last_presented: vec![None; count],
            frame: 0,
        }
    }
    fn present(
        &mut self,
        index: usize,
        background: Color,
        marker: Option<f32>,
        lost: bool,
    ) -> Vec<Rectangle> {
        let age = if lost {
            // Age zero represents newly acquired/invalid content, not a usable
            // reference to whichever buffer was presented most recently.
            self.pixels[index].fill(0x0506_0708);
            0
        } else {
            self.last_presented[index].map_or(0, |previous| {
                u8::try_from(self.frame - previous).expect("bounded fixture age")
            })
        };
        let expected = full_frame(&self.viewport, background, marker);
        let mut renderer = scene(marker);
        let damage = render_buffer(
            &mut renderer,
            &mut self.mask,
            &mut self.history,
            &self.viewport,
            background,
            age,
            &mut self.pixels[index],
        );
        let differences = self.pixels[index]
            .iter()
            .zip(&expected)
            .filter(|(actual, expected)| actual != expected)
            .count();
        let first = self.pixels[index]
            .iter()
            .zip(&expected)
            .enumerate()
            .find(|(_, (actual, expected))| actual != expected)
            .map(|(position, (actual, expected))| (position, *actual, *expected));
        assert_eq!(
            differences, 0,
            "frame={} buffer={index} age={age} background={background:?} first_pixel_difference={first:?}",
            self.frame
        );
        self.last_presented[index] = Some(self.frame);
        self.frame += 1;
        damage
    }
    fn bounds(&self) -> Rectangle {
        Rectangle::with_size(self.viewport.logical_size())
    }
}

#[test]
fn background_transition_repaints_both_age_two_buffers_with_identical_layers() {
    let mut buffers = Buffers::new(2, 1);
    assert_ne!(
        full_frame(&buffers.viewport, LIGHT, Some(54.0))[0],
        full_frame(&buffers.viewport, DARK, Some(54.0))[0]
    );
    let _ = buffers.present(0, LIGHT, Some(54.0), false);
    let _ = buffers.present(1, LIGHT, Some(54.0), false);
    let first = buffers.present(0, DARK, Some(54.0), false);
    assert_eq!(first, vec![buffers.bounds()]);
    // The most recently presented frame is already dark, but buffer 1 still
    // contains light pixels. Identical primitive lists must not skip its clear.
    // The original global-background comparison fails this pixel oracle here.
    let second = buffers.present(1, DARK, Some(54.0), false);
    assert_eq!(second, vec![buffers.bounds()]);
    assert!(buffers.present(0, DARK, Some(54.0), false).is_empty());
    assert!(buffers.present(1, DARK, Some(54.0), false).is_empty());
}

#[test]
fn three_rotating_buffers_match_full_frames_through_background_aba_at_scale_two() {
    let mut buffers = Buffers::new(3, 2);
    let backgrounds = [
        LIGHT, LIGHT, LIGHT, LIGHT, LIGHT, LIGHT, DARK, DARK, DARK, LIGHT, DARK, LIGHT, LIGHT,
        LIGHT, LIGHT, DARK, DARK, DARK, DARK,
    ];
    for (frame, background) in backgrounds.into_iter().enumerate() {
        let damage = buffers.present(frame % 3, background, Some(54.0), false);
        if [5, 14, 18].contains(&frame) {
            assert!(
                damage.is_empty(),
                "unchanged warmed frame {frame} should not repaint"
            );
        }
        if [6, 7, 8].contains(&frame) {
            assert_eq!(
                damage,
                vec![buffers.bounds()],
                "each stale rotating buffer requires a clear"
            );
        }
    }
}

#[test]
fn unchanged_background_keeps_sparse_updates_and_age_zero_forces_full_redraw() {
    let mut buffers = Buffers::new(2, 1);
    for frame in 0..4 {
        let _ = buffers.present(frame % 2, LIGHT, Some(54.0), false);
    }
    for (frame, marker) in [Some(72.0), Some(72.0), None, None].into_iter().enumerate() {
        let damage = buffers.present(frame % 2, LIGHT, marker, false);
        assert!(!damage.is_empty());
        let area: f32 = damage
            .iter()
            .map(|region| region.width * region.height)
            .sum();
        assert!(
            area < (WIDTH * HEIGHT) as f32,
            "unchanged background should retain sparse damage: {damage:?}"
        );
    }
    assert!(buffers.present(0, LIGHT, None, false).is_empty());
    assert!(buffers.present(1, LIGHT, None, false).is_empty());
    let fresh = buffers.present(0, LIGHT, None, true);
    assert_eq!(fresh, vec![buffers.bounds()]);
    assert!(buffers.present(1, LIGHT, None, false).is_empty());
}
