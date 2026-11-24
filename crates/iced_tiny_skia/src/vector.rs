use crate::core::svg::{Data, Handle};
use crate::core::{Color, Rectangle, Size};

use resvg::usvg;
use rustc_hash::{FxHashMap, FxHashSet};
use tiny_skia::Transform;

use std::cell::RefCell;
use std::collections::hash_map;
use std::fs;
use std::panic;
use std::sync::{Arc, OnceLock};

#[derive(Debug)]
pub struct Pipeline {
    cache: RefCell<Cache>,
}

impl Pipeline {
    pub fn new() -> Self {
        Self {
            cache: RefCell::new(Cache::default()),
        }
    }

    pub fn viewport_dimensions(&self, handle: &Handle) -> Size<u32> {
        self.cache
            .borrow_mut()
            .viewport_dimensions(handle)
            .unwrap_or(Size::new(0, 0))
    }

    pub fn draw(
        &mut self,
        handle: &Handle,
        color: Option<Color>,
        bounds: Rectangle,
        opacity: f32,
        pixels: &mut tiny_skia::PixmapMut<'_>,
        transform: Transform,
        clip_mask: Option<&tiny_skia::Mask>,
    ) {
        if let Some(image) = self.cache.borrow_mut().draw(
            handle,
            color,
            Size::new(
                (bounds.width * transform.sx) as u32,
                (bounds.height * transform.sy) as u32,
            ),
        ) {
            pixels.draw_pixmap(
                (bounds.x * transform.sx) as i32,
                (bounds.y * transform.sy) as i32,
                image,
                &tiny_skia::PixmapPaint {
                    opacity,
                    ..tiny_skia::PixmapPaint::default()
                },
                Transform::default(),
                clip_mask,
            );
        }
    }

    pub fn trim_cache(&mut self) {
        self.cache.borrow_mut().trim();
    }
}

#[derive(Default)]
struct Cache {
    trees: FxHashMap<u64, Option<resvg::usvg::Tree>>,
    tree_hits: FxHashSet<u64>,
    rasters: FxHashMap<RasterKey, tiny_skia::Pixmap>,
    raster_hits: FxHashSet<RasterKey>,
    fontdb: OnceLock<Arc<usvg::fontdb::Database>>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
struct RasterKey {
    id: u64,
    color: Option<[u8; 4]>,
    size: Size<u32>,
}

impl Cache {
    fn load(&mut self, handle: &Handle) -> Option<&usvg::Tree> {
        let id = handle.id();

        if let hash_map::Entry::Vacant(entry) = self.trees.entry(id) {
            let options = font_options(&self.fontdb);
            let svg = match handle.data() {
                Data::Path(path) => {
                    fs::read_to_string(path).ok().and_then(|contents| {
                        usvg::Tree::from_str(&contents, &options).ok()
                    })
                }
                Data::Bytes(bytes) => {
                    usvg::Tree::from_data(bytes, &options).ok()
                }
            };

            let _ = entry.insert(svg);
        }

        let _ = self.tree_hits.insert(id);
        self.trees.get(&id).unwrap().as_ref()
    }

    fn viewport_dimensions(&mut self, handle: &Handle) -> Option<Size<u32>> {
        let tree = self.load(handle)?;
        let size = tree.size();

        Some(Size::new(size.width() as u32, size.height() as u32))
    }

    fn draw(
        &mut self,
        handle: &Handle,
        color: Option<Color>,
        size: Size<u32>,
    ) -> Option<tiny_skia::PixmapRef<'_>> {
        if size.width == 0 || size.height == 0 {
            return None;
        }

        let key = RasterKey {
            id: handle.id(),
            color: color.map(Color::into_rgba8),
            size,
        };

        #[allow(clippy::map_entry)]
        if !self.rasters.contains_key(&key) {
            let tree = self.load(handle)?;

            let mut image = tiny_skia::Pixmap::new(size.width, size.height)?;

            let tree_size = tree.size().to_int_size();

            let target_size = if size.width > size.height {
                tree_size.scale_to_width(size.width)
            } else {
                tree_size.scale_to_height(size.height)
            };

            let transform = if let Some(target_size) = target_size {
                let tree_size = tree_size.to_size();
                let target_size = target_size.to_size();

                tiny_skia::Transform::from_scale(
                    target_size.width() / tree_size.width(),
                    target_size.height() / tree_size.height(),
                )
            } else {
                tiny_skia::Transform::default()
            };

            // SVG rendering can panic on malformed or complex vectors.
            // We catch panics to prevent crashes and continue gracefully.
            let render = panic::catch_unwind(panic::AssertUnwindSafe(|| {
                resvg::render(tree, transform, &mut image.as_mut());
            }));

            if let Err(error) = render {
                log::warn!("SVG rendering for {handle:?} panicked: {error:?}");
            }

            if let Some([r, g, b, _]) = key.color {
                // Apply color filter
                for pixel in
                    bytemuck::cast_slice_mut::<u8, u32>(image.data_mut())
                {
                    *pixel = bytemuck::cast(
                        tiny_skia::ColorU8::from_rgba(
                            b,
                            g,
                            r,
                            (*pixel >> 24) as u8,
                        )
                        .premultiply(),
                    );
                }
            } else {
                // Swap R and B channels for `softbuffer` presentation
                for pixel in
                    bytemuck::cast_slice_mut::<u8, u32>(image.data_mut())
                {
                    *pixel = *pixel & 0xFF00_FF00
                        | ((0x0000_00FF & *pixel) << 16)
                        | ((0x00FF_0000 & *pixel) >> 16);
                }
            }

            let _ = self.rasters.insert(key, image);
        }

        let _ = self.raster_hits.insert(key);
        self.rasters.get(&key).map(tiny_skia::Pixmap::as_ref)
    }

    fn trim(&mut self) {
        self.trees.retain(|key, _| self.tree_hits.contains(key));
        self.rasters.retain(|key, _| self.raster_hits.contains(key));

        self.tree_hits.clear();
        self.raster_hits.clear();
    }
}

fn font_options(
    fontdb: &OnceLock<Arc<usvg::fontdb::Database>>,
) -> usvg::Options<'_> {
    let select_font = usvg::FontResolver::default_font_selector();
    usvg::Options {
        fontdb: fontdb.get().cloned().unwrap_or_default(),
        font_resolver: usvg::FontResolver {
            select_font: Box::new(move |font, parsed_fontdb| {
                // Path-only images need no fonts. Populate an empty parsing
                // database only when usvg first resolves actual text; nested
                // SVG images can each start with the original empty database.
                if parsed_fontdb.is_empty() {
                    *parsed_fontdb = Arc::clone(fontdb.get_or_init(|| {
                        let mut fonts = usvg::fontdb::Database::new();
                        fonts.load_system_fonts();
                        Arc::new(fonts)
                    }));
                }
                select_font(font, parsed_fontdb)
            }),
            ..usvg::FontResolver::default()
        },
        ..usvg::Options::default()
    }
}

impl std::fmt::Debug for Cache {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Cache")
            .field("tree_hits", &self.tree_hits)
            .field("rasters", &self.rasters)
            .field("raster_hits", &self.raster_hits)
            .finish_non_exhaustive()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn path_only_images_render_and_reuse_cache_without_loading_fonts() {
        let handle = Handle::from_memory(
            br#"<svg xmlns="http://www.w3.org/2000/svg" width="8" height="8">
                <path d="M0 0H8V8H0Z" fill="red"/>
            </svg>"#
                .as_slice(),
        );
        let mut cache = Cache::default();
        assert_eq!(cache.viewport_dimensions(&handle), Some(Size::new(8, 8)));
        assert!(cache.fontdb.get().is_none());
        for _ in 0..2 {
            let pixels = cache.draw(&handle, None, Size::new(8, 8)).unwrap();
            assert!(
                pixels
                    .data()
                    .chunks_exact(4)
                    .all(|pixel| pixel == [0, 0, 255, 255])
            );
            assert_eq!(
                cache.viewport_dimensions(&handle),
                Some(Size::new(8, 8))
            );
            assert!(cache.fontdb.get().is_none());
        }
    }

    fn render(tree: &usvg::Tree) -> tiny_skia::Pixmap {
        let size = tree.size().to_int_size();
        let mut image =
            tiny_skia::Pixmap::new(size.width(), size.height()).unwrap();
        resvg::render(tree, Transform::default(), &mut image.as_mut());
        image
    }

    #[test]
    fn late_font_initialization_preserves_text_and_nested_image_layout() {
        let database = OnceLock::new();
        let options = font_options(&database);
        assert!(options.fontdb.is_empty());
        let mut fonts = usvg::fontdb::Database::new();
        fonts.load_font_data(
            include_bytes!("../../../assets/SpaceGrotesk.ttf").to_vec(),
        );
        let fonts = Arc::new(fonts);
        assert!(database.set(Arc::clone(&fonts)).is_ok());

        // Each embedded image starts with the original empty Options database.
        let image = "data:image/svg+xml;base64,PHN2ZyB4bWxucz0iaHR0cDovL3d3dy53My5vcmcvMjAwMC9zdmciIHdpZHRoPSI2NCIgaGVpZ2h0PSIyOCI+PHRleHQgeD0iMiIgeT0iMjIiIGZvbnQtZmFtaWx5PSJTcGFjZSBHcm90ZXNrIiBmb250LXNpemU9IjIwIiBmaWxsPSJ3aGl0ZSI+QUI8L3RleHQ+PC9zdmc+";
        let svg = format!(
            r#"<svg xmlns="http://www.w3.org/2000/svg" width="128" height="64">
                <text x="2" y="22" font-family="Space Grotesk" font-size="20" fill="white">AB</text>
                <image x="0" y="32" width="64" height="28" href="{image}"/>
                <image x="64" y="32" width="64" height="28" href="{image}"/>
            </svg>"#
        );
        let lazy = usvg::Tree::from_str(&svg, &options).unwrap();
        assert!(Arc::ptr_eq(lazy.fontdb(), &fonts));
        let eager = usvg::Tree::from_str(
            &svg,
            &usvg::Options {
                fontdb: Arc::clone(&fonts),
                ..usvg::Options::default()
            },
        )
        .unwrap();
        let actual = render(&lazy);
        let expected = render(&eager);
        assert_eq!(actual.data(), expected.data());
        for (left, top, right, bottom) in
            [(0, 0, 64, 28), (0, 32, 64, 60), (64, 32, 128, 60)]
        {
            assert!(actual.data().chunks_exact(4).enumerate().any(
                |(index, pixel)| {
                    let x = index % 128;
                    let y = index / 128;
                    x >= left
                        && x < right
                        && y >= top
                        && y < bottom
                        && pixel[3] != 0
                }
            ));
        }
    }

    #[test]
    fn an_initialized_empty_font_database_is_reused() {
        let database = OnceLock::new();
        let options = font_options(&database);
        let empty = Arc::new(usvg::fontdb::Database::new());
        assert!(database.set(Arc::clone(&empty)).is_ok());
        for _ in 0..2 {
            let tree = usvg::Tree::from_str(
                r#"<svg xmlns="http://www.w3.org/2000/svg" width="20" height="20">
                    <text x="0" y="15">A</text>
                </svg>"#,
                &options,
            ).unwrap();
            assert!(tree.fontdb().is_empty());
            assert!(Arc::ptr_eq(tree.fontdb(), &empty));
        }
    }
}
