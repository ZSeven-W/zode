use std::{collections::HashMap, sync::Arc};

use jian_core::render::ImageSource;
#[cfg(test)]
use jian_core::{geometry::Point, render::TextRun};
use jian_render::{parse_svg_path, JianTextEngine, PathSeg};
#[cfg(test)]
use jian_widgets::Point2D;
use jian_widgets::{Rect, TextMetrics};

use super::text_metrics::TextMetricsEngine;

/// Upper bound on cached parsed SVG icon paths before the cache is cleared.
const SVG_PATH_CACHE_CAP: usize = 256;

/// Upper bound on distinct `image_id`s cached before least-recently-used
/// eviction kicks in.
const IMAGE_SOURCE_CACHE_CAP: usize = 256;

struct CachedImageSource {
    key: Arc<str>,
    bytes: Arc<Vec<u8>>,
    last_used: u64,
}

impl CachedImageSource {
    fn new(image_id: u64, encoded: &[u8], last_used: u64) -> Self {
        Self {
            key: Arc::from(format!("zode-image:{image_id:016x}")),
            bytes: Arc::new(encoded.to_vec()),
            last_used,
        }
    }

    fn to_image_source(&self) -> ImageSource {
        ImageSource::KeyedBytes {
            key: Arc::clone(&self.key),
            bytes: Arc::clone(&self.bytes),
        }
    }
}

/// Tight 2D bounding box of a parsed or transformed vector path.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct PathBounds {
    pub left: f32,
    pub top: f32,
    pub right: f32,
    pub bottom: f32,
}

impl PathBounds {
    pub fn width(self) -> f32 {
        (self.right - self.left).max(0.0)
    }

    pub fn height(self) -> f32 {
        (self.bottom - self.top).max(0.0)
    }

    #[cfg(test)]
    pub fn center_x(self) -> f32 {
        (self.left + self.right) * 0.5
    }

    #[cfg(test)]
    pub fn center_y(self) -> f32 {
        (self.top + self.bottom) * 0.5
    }
}

/// Canvas-independent renderer state kept across frames for text, image, and SVG caches.
pub struct NativeBackend {
    text_engine: Arc<JianTextEngine>,
    text_engine_generation: u64,
    image_sources: HashMap<u64, CachedImageSource>,
    image_tick: u64,
    dpi: f32,
    text_metrics: TextMetricsEngine,
    svg_paths: HashMap<String, Vec<PathSeg>>,
    font_family_override: Option<String>,
}

impl NativeBackend {
    pub fn new(dpi: f32) -> Self {
        Self::with_font_family(dpi, None)
    }

    pub(crate) fn with_font_family(dpi: f32, font_family_override: Option<String>) -> Self {
        Self {
            text_engine: Arc::new(JianTextEngine::new()),
            text_engine_generation: jian_text::font_generation(),
            image_sources: HashMap::new(),
            image_tick: 0,
            dpi,
            text_metrics: TextMetricsEngine::new(),
            svg_paths: HashMap::new(),
            font_family_override,
        }
    }

    pub fn dpi_scale(&self) -> f32 {
        self.dpi
    }

    pub(crate) fn text_engine(&mut self) -> Arc<JianTextEngine> {
        let current = jian_text::font_generation();
        if current != self.text_engine_generation {
            self.text_engine = Arc::new(JianTextEngine::new());
            self.text_engine_generation = current;
        }
        Arc::clone(&self.text_engine)
    }

    pub(crate) fn font_family_override(&self) -> Option<&str> {
        self.font_family_override.as_deref()
    }

    #[cfg(test)]
    pub(crate) fn prepare_text_run(&self, source: &TextRun, origin: Point2D) -> TextRun {
        let mut run = source.clone();
        if let Some(family) = self.font_family_override.as_deref() {
            run.font_family = family.to_string();
        }
        run.origin = Point::new(run.origin.x + origin.x, run.origin.y + origin.y);
        run
    }

    pub fn svg_path(&mut self, d: &str, rect: Rect) -> Option<Vec<PathSeg>> {
        let segments = self.parsed_svg_path(d)?;
        let bounds = compute_path_bounds(&segments)?;
        if bounds.width() <= 0.0 || bounds.height() <= 0.0 {
            return None;
        }
        let sx = rect.size.x / bounds.width();
        let sy = rect.size.y / bounds.height();
        let tx = rect.origin.x - bounds.left * sx;
        let ty = rect.origin.y - bounds.top * sy;
        Some(transform_segments(&segments, sx, sy, tx, ty))
    }

    pub fn svg_path_with_viewbox(
        &mut self,
        d: &str,
        rect: Rect,
        viewbox: f32,
    ) -> Option<Vec<PathSeg>> {
        if viewbox <= 0.0 || rect.size.x <= 0.0 || rect.size.y <= 0.0 {
            return None;
        }
        let segments = self.parsed_svg_path(d)?;
        let scale = (rect.size.x / viewbox).min(rect.size.y / viewbox);
        let scaled_viewbox = viewbox * scale;
        let tx = rect.origin.x + (rect.size.x - scaled_viewbox) * 0.5;
        let ty = rect.origin.y + (rect.size.y - scaled_viewbox) * 0.5;
        Some(transform_segments(&segments, scale, scale, tx, ty))
    }

    fn parsed_svg_path(&mut self, d: &str) -> Option<Vec<PathSeg>> {
        if let Some(cached) = self.svg_paths.get(d) {
            return Some(cached.clone());
        }
        let segments = parse_svg_path(d).ok()?;
        if segments.is_empty() {
            return None;
        }
        if self.svg_paths.len() >= SVG_PATH_CACHE_CAP {
            self.svg_paths.clear();
        }
        self.svg_paths.insert(d.to_owned(), segments.clone());
        Some(segments)
    }

    pub fn measure_text(
        &mut self,
        text: &str,
        font_size: f32,
        family: Option<&str>,
        weight: u16,
        italic: bool,
    ) -> f32 {
        let family = self.font_family_for_measure(family).map(str::to_owned);
        self.text_metrics
            .measure_width(text, font_size, family.as_deref(), weight, italic)
    }

    pub fn measure_text_metrics(
        &mut self,
        text: &str,
        font_size: f32,
        family: Option<&str>,
        weight: u16,
        italic: bool,
    ) -> TextMetrics {
        let family = self
            .font_family_override
            .as_deref()
            .or(family)
            .map(str::to_owned);
        self.text_metrics
            .measure(text, font_size, family.as_deref(), weight, italic)
    }

    fn font_family_for_measure<'a>(&'a self, requested: Option<&'a str>) -> Option<&'a str> {
        self.font_family_override.as_deref().or(requested)
    }

    /// Resolve an encoded source by the stable caller-provided image ID.
    /// The first ID-to-bytes binding wins.
    pub(crate) fn image_source(&mut self, image_id: u64, encoded: &[u8]) -> ImageSource {
        self.image_tick = self.image_tick.wrapping_add(1);
        let tick = self.image_tick;
        match self.image_sources.entry(image_id) {
            std::collections::hash_map::Entry::Occupied(entry) => {
                let cached = entry.into_mut();
                cached.last_used = tick;
                cached.to_image_source()
            }
            std::collections::hash_map::Entry::Vacant(entry) => {
                let source = entry
                    .insert(CachedImageSource::new(image_id, encoded, tick))
                    .to_image_source();
                self.evict_image_sources_if_over_cap();
                source
            }
        }
    }

    fn evict_image_sources_if_over_cap(&mut self) {
        while self.image_sources.len() > IMAGE_SOURCE_CACHE_CAP {
            let Some(victim) = self
                .image_sources
                .iter()
                .min_by_key(|(_, entry)| entry.last_used)
                .map(|(id, _)| *id)
            else {
                break;
            };
            self.image_sources.remove(&victim);
        }
    }
}

pub fn compute_path_bounds(segments: &[PathSeg]) -> Option<PathBounds> {
    let mut left = f32::INFINITY;
    let mut top = f32::INFINITY;
    let mut right = f32::NEG_INFINITY;
    let mut bottom = f32::NEG_INFINITY;
    let mut include = |x: f32, y: f32| {
        if x.is_finite() && y.is_finite() {
            left = left.min(x);
            top = top.min(y);
            right = right.max(x);
            bottom = bottom.max(y);
        }
    };
    for seg in segments {
        match *seg {
            PathSeg::MoveTo([x, y]) | PathSeg::LineTo([x, y]) => include(x, y),
            PathSeg::QuadTo([x1, y1], [x2, y2]) => {
                include(x1, y1);
                include(x2, y2);
            }
            PathSeg::CubicTo([x1, y1], [x2, y2], [x3, y3]) => {
                include(x1, y1);
                include(x2, y2);
                include(x3, y3);
            }
            PathSeg::Close => {}
        }
    }
    (left.is_finite() && top.is_finite() && right.is_finite() && bottom.is_finite()).then_some(
        PathBounds {
            left,
            top,
            right,
            bottom,
        },
    )
}

fn transform_segments(segments: &[PathSeg], sx: f32, sy: f32, tx: f32, ty: f32) -> Vec<PathSeg> {
    let xf = |[x, y]: [f32; 2]| [x * sx + tx, y * sy + ty];
    segments
        .iter()
        .map(|seg| match *seg {
            PathSeg::MoveTo(p) => PathSeg::MoveTo(xf(p)),
            PathSeg::LineTo(p) => PathSeg::LineTo(xf(p)),
            PathSeg::QuadTo(c, p) => PathSeg::QuadTo(xf(c), xf(p)),
            PathSeg::CubicTo(c1, c2, p) => PathSeg::CubicTo(xf(c1), xf(c2), xf(p)),
            PathSeg::Close => PathSeg::Close,
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use jian_core::render::ImageSource;
    use jian_widgets::{Color, Painter, Point2D, Rect, TextLayout};

    use crate::render::{FramePainter, RasterSurface};

    use super::{compute_path_bounds, NativeBackend};

    const SNAPSHOT_REGULAR: &[u8] =
        include_bytes!("../../tests/fonts/NotoSansSC-Regular.subset.ttf");
    const SNAPSHOT_SEMIBOLD: &[u8] =
        include_bytes!("../../tests/fonts/NotoSansSC-SemiBold.subset.ttf");

    #[test]
    fn svg_path_with_viewbox_preserves_icon_aspect_ratio_and_padding() {
        const FOLDER_ICON: &str = "M3 5H10L12 7H21V19H3Z";

        let mut backend = NativeBackend::new(1.0);
        let target = Rect::xywh(10.0, 20.0, 16.0, 16.0);
        let path = backend
            .svg_path_with_viewbox(FOLDER_ICON, target, 24.0)
            .expect("folder icon should parse");
        let bounds = compute_path_bounds(&path).expect("folder bounds");

        assert!((bounds.width() / bounds.height() - 18.0 / 14.0).abs() < 0.001);
        assert!(bounds.width() < target.size.x);
        assert!(bounds.height() < target.size.y);
        assert!(bounds.left >= target.origin.x);
        assert!(bounds.top >= target.origin.y);
        assert!(bounds.right <= target.origin.x + target.size.x);
        assert!(bounds.bottom <= target.origin.y + target.size.y);
        assert!((bounds.center_x() - (target.origin.x + target.size.x / 2.0)).abs() < 0.001);
        assert!((bounds.center_y() - (target.origin.y + target.size.y / 2.0)).abs() < 0.001);
    }

    #[test]
    fn repeated_svg_path_reuses_the_cached_parse_across_different_rects() {
        const FOLDER_ICON: &str = "M3 5H10L12 7H21V19H3Z";
        let mut backend = NativeBackend::new(1.0);

        let first = backend
            .svg_path(FOLDER_ICON, Rect::xywh(0.0, 0.0, 16.0, 16.0))
            .expect("folder icon should parse");
        assert_eq!(backend.svg_paths.len(), 1);

        let second = backend
            .svg_path(FOLDER_ICON, Rect::xywh(40.0, 12.0, 20.0, 20.0))
            .expect("cached parse should still transform for a different rect");
        assert_eq!(
            backend.svg_paths.len(),
            1,
            "second call with the same `d` must reuse the cached parse"
        );

        assert_ne!(compute_path_bounds(&first), compute_path_bounds(&second));
    }

    #[test]
    fn svg_path_and_viewbox_variant_share_the_same_cache_entry() {
        const ICON: &str = "M3 5H10L12 7H21V19H3Z";
        let mut backend = NativeBackend::new(1.0);
        let rect = Rect::xywh(0.0, 0.0, 24.0, 24.0);

        backend
            .svg_path(ICON, rect)
            .expect("plain path should parse");
        assert_eq!(backend.svg_paths.len(), 1);

        backend
            .svg_path_with_viewbox(ICON, rect, 24.0)
            .expect("viewbox path should parse");
        assert_eq!(
            backend.svg_paths.len(),
            1,
            "the viewbox variant should hit the same cache entry as `svg_path`"
        );
    }

    #[test]
    fn svg_path_cache_clears_once_over_capacity() {
        let mut backend = NativeBackend::new(1.0);
        let rect = Rect::xywh(0.0, 0.0, 16.0, 16.0);

        for i in 0..super::SVG_PATH_CACHE_CAP {
            let d = format!("M0 0H10V{}H0Z", 15 + i);
            assert!(
                backend.svg_path(&d, rect).is_some(),
                "distinct rectangle path should parse"
            );
        }
        assert_eq!(backend.svg_paths.len(), super::SVG_PATH_CACHE_CAP);

        assert!(backend.svg_path("M0 0H10V1000H0Z", rect).is_some());
        assert_eq!(
            backend.svg_paths.len(),
            1,
            "cache should clear before inserting past capacity"
        );
    }

    #[test]
    fn repeated_image_id_reuses_the_same_encoded_bytes() {
        let mut backend = NativeBackend::new(1.0);

        let first = backend.image_source(7, b"full repository png");
        let second = backend.image_source(7, b"full repository png");
        let (
            ImageSource::KeyedBytes {
                key: first_key,
                bytes: first_bytes,
            },
            ImageSource::KeyedBytes {
                key: second_key,
                bytes: second_bytes,
            },
        ) = (first, second)
        else {
            panic!("native images should use keyed encoded bytes");
        };

        assert_eq!(first_key.as_ref(), "zode-image:0000000000000007");
        assert!(Arc::ptr_eq(&first_key, &second_key));
        assert!(Arc::ptr_eq(&first_bytes, &second_bytes));
    }

    #[test]
    fn image_source_cache_stays_bounded_under_sustained_fresh_ids() {
        let mut backend = NativeBackend::new(1.0);
        for id in 0..(super::IMAGE_SOURCE_CACHE_CAP as u64 + 50) {
            backend.image_source(id, b"frame bytes");
        }
        assert_eq!(backend.image_sources.len(), super::IMAGE_SOURCE_CACHE_CAP);
    }

    #[test]
    fn image_source_cache_evicts_the_least_recently_used_entry_first() {
        let mut backend = NativeBackend::new(1.0);
        for id in 0..super::IMAGE_SOURCE_CACHE_CAP as u64 {
            backend.image_source(id, b"static asset bytes");
        }
        assert_eq!(backend.image_sources.len(), super::IMAGE_SOURCE_CACHE_CAP);

        backend.image_source(0, b"static asset bytes");
        backend.image_source(super::IMAGE_SOURCE_CACHE_CAP as u64, b"new entry");

        assert!(backend
            .image_sources
            .contains_key(&(super::IMAGE_SOURCE_CACHE_CAP as u64)));
        assert!(backend.image_sources.contains_key(&0));
        assert!(!backend.image_sources.contains_key(&1));
    }

    #[test]
    fn evicted_static_asset_id_is_transparently_recreated_on_next_draw() {
        let mut backend = NativeBackend::new(1.0);
        for id in 0..(super::IMAGE_SOURCE_CACHE_CAP as u64 + 1) {
            backend.image_source(id, b"static asset bytes");
        }
        assert!(!backend.image_sources.contains_key(&0), "id 0 was evicted");

        let ImageSource::KeyedBytes { key, .. } = backend.image_source(0, b"static asset bytes")
        else {
            panic!("native images should use keyed encoded bytes");
        };
        assert_eq!(key.as_ref(), "zode-image:0000000000000000");
    }

    #[test]
    fn repeated_image_id_keeps_the_first_encoded_bytes() {
        let mut backend = NativeBackend::new(1.0);

        let first = backend.image_source(7, b"first png");
        let second = backend.image_source(7, b"different png");
        let (
            ImageSource::KeyedBytes {
                key: first_key,
                bytes: first_bytes,
            },
            ImageSource::KeyedBytes {
                key: second_key,
                bytes: second_bytes,
            },
        ) = (first, second)
        else {
            panic!("native images should use keyed encoded bytes");
        };

        assert!(Arc::ptr_eq(&first_key, &second_key));
        assert!(Arc::ptr_eq(&first_bytes, &second_bytes));
        assert_eq!(second_bytes.as_slice(), b"first png");
    }

    #[test]
    fn injected_family_overrides_paint_and_measure_requests() {
        let _ = jian_text::register_bundled_fonts(vec![
            SNAPSHOT_REGULAR.to_vec(),
            SNAPSHOT_SEMIBOLD.to_vec(),
        ]);
        let mut backend =
            NativeBackend::with_font_family(1.0, Some("Zode Snapshot Sans SC".to_string()));
        let mut explicit = NativeBackend::new(1.0);
        let layout = TextLayout::single_run(
            "snapshot",
            "system-ui",
            14.0,
            Color::BLACK.to_jian(),
            Point2D::new(2.0, 3.0),
        );

        let painted = backend.prepare_text_run(&layout.runs()[0], Point2D::new(5.0, 7.0));
        let measured_with_override =
            backend.measure_text("snapshot", 14.0, Some("system-ui"), 400, false);
        let measured_explicitly =
            explicit.measure_text("snapshot", 14.0, Some("Zode Snapshot Sans SC"), 400, false);

        assert_eq!(painted.font_family, "Zode Snapshot Sans SC");
        assert_eq!(painted.origin.x, 7.0);
        assert_eq!(painted.origin.y, 10.0);
        assert!(measured_with_override > 0.0);
        assert!((measured_with_override - measured_explicitly).abs() < f32::EPSILON);
        assert_eq!(
            backend.font_family_for_measure(Some("ui-monospace")),
            Some("Zode Snapshot Sans SC")
        );
        assert_eq!(
            backend.font_family_for_measure(None),
            Some("Zode Snapshot Sans SC")
        );
    }

    #[test]
    fn default_backend_preserves_requested_system_family() {
        let backend = NativeBackend::new(1.0);
        let layout = TextLayout::single_run(
            "runtime",
            "system-ui",
            14.0,
            Color::BLACK.to_jian(),
            Point2D::new(0.0, 0.0),
        );

        let painted = backend.prepare_text_run(&layout.runs()[0], Point2D::new(0.0, 0.0));

        assert_eq!(painted.font_family, "system-ui");
        assert_eq!(
            backend.font_family_for_measure(Some("system-ui")),
            Some("system-ui")
        );
        assert_eq!(backend.font_family_for_measure(None), None);
    }

    #[test]
    fn repeated_text_metrics_are_cached_per_style() {
        let mut backend = NativeBackend::new(1.0);

        let first =
            backend.measure_text_metrics("cached control", 13.0, Some("system-ui"), 400, false);
        let second =
            backend.measure_text_metrics("cached control", 13.0, Some("system-ui"), 400, false);

        assert_eq!(first, second);
        assert_eq!(backend.text_metrics.cache_len(), 1);

        backend.measure_text_metrics("cached control", 14.0, Some("system-ui"), 400, false);
        assert_eq!(backend.text_metrics.cache_len(), 2);
    }

    #[test]
    fn wgpu_text_rendering_is_deterministic_across_repeated_draws() {
        const DPI: f32 = 1.5;
        const WIDTH: u32 = 480;
        const HEIGHT: u32 = 144;
        let _ = jian_text::register_bundled_fonts(vec![
            SNAPSHOT_REGULAR.to_vec(),
            SNAPSHOT_SEMIBOLD.to_vec(),
        ]);
        let layout = TextLayout::single_run(
            "Cached text 文字",
            "Zode Snapshot Sans SC",
            17.0,
            Color::BLACK.to_jian(),
            Point2D::new(3.25, 2.5),
        )
        .with_font_weight(600);
        let origin = Point2D::new(21.5, 19.25);
        let mut backend = NativeBackend::new(DPI);

        let mut first = RasterSurface::new(WIDTH, HEIGHT).expect("first surface");
        first.clear(Color::WHITE);
        first.set_scale(DPI);
        {
            let mut painter = FramePainter::new(&mut backend, &mut first);
            painter.draw_text(&layout, origin);
        }

        let mut second = RasterSurface::new(WIDTH, HEIGHT).expect("second surface");
        second.clear(Color::WHITE);
        second.set_scale(DPI);
        {
            let mut painter = FramePainter::new(&mut backend, &mut second);
            painter.draw_text(&layout, origin);
        }

        let mut first_pixels = vec![0; (WIDTH * HEIGHT * 4) as usize];
        let mut second_pixels = vec![0; first_pixels.len()];
        assert!(first.read_rgba8(&mut first_pixels));
        assert!(second.read_rgba8(&mut second_pixels));
        assert_eq!(first_pixels, second_pixels);
        assert!(
            first_pixels
                .chunks_exact(4)
                .any(|px| px[0] < 200 || px[1] < 200 || px[2] < 200),
            "expected visible dark text pixels on white background"
        );
    }
}
