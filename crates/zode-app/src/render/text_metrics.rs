use jian_core::layout::measure::{FontStyleKind, MeasureBackend, MeasureRequest, StyledRun};
use jian_text::{
    font_generation, FontSystem, GlyphRasterizer, JianMeasure, ParagraphSpec, RasterRequest,
    SubpixelBin, TextAlign, TextShaper,
};
use jian_widgets::TextMetrics;

#[derive(Debug)]
struct CachedTextMetrics {
    text: Box<str>,
    family: Option<Box<str>>,
    font_size_bits: u32,
    weight: u16,
    italic: bool,
    metrics: TextMetrics,
}

impl CachedTextMetrics {
    fn matches(
        &self,
        text: &str,
        family: Option<&str>,
        font_size: f32,
        weight: u16,
        italic: bool,
    ) -> bool {
        self.text.as_ref() == text
            && self.family.as_deref() == family
            && self.font_size_bits == font_size.to_bits()
            && self.weight == weight
            && self.italic == italic
    }
}

const MAX_CACHE_ENTRIES: usize = 512;

pub(super) struct TextMetricsEngine {
    font_system: FontSystem,
    shaper: TextShaper,
    rasterizer: GlyphRasterizer,
    paragraph: JianMeasure,
    cache: Vec<CachedTextMetrics>,
    font_generation: u64,
}

impl TextMetricsEngine {
    pub(super) fn new() -> Self {
        Self {
            font_system: FontSystem::new(),
            shaper: TextShaper::new(),
            rasterizer: GlyphRasterizer::new(),
            paragraph: JianMeasure::new(),
            cache: Vec::new(),
            font_generation: font_generation(),
        }
    }

    pub(super) fn measure_width(
        &mut self,
        text: &str,
        font_size: f32,
        family: Option<&str>,
        weight: u16,
        italic: bool,
    ) -> f32 {
        self.refresh_cache_generation();
        if text.is_empty() {
            return 0.0;
        }
        let runs = [StyledRun {
            text,
            font_family: family,
            font_size: sanitize_size(font_size),
            font_weight: weight,
            font_style: if italic {
                FontStyleKind::Italic
            } else {
                FontStyleKind::Normal
            },
            letter_spacing: 0.0,
        }];
        self.paragraph
            .measure(&MeasureRequest {
                runs: &runs,
                line_height: 0.0,
                max_width: None,
            })
            .width
    }

    pub(super) fn measure(
        &mut self,
        text: &str,
        font_size: f32,
        family: Option<&str>,
        weight: u16,
        italic: bool,
    ) -> TextMetrics {
        self.refresh_cache_generation();
        if let Some(cached) = self
            .cache
            .iter()
            .find(|cached| cached.matches(text, family, font_size, weight, italic))
        {
            return cached.metrics;
        }

        let metrics = self.compute(text, font_size, family, weight, italic);
        let cached = CachedTextMetrics {
            text: text.into(),
            family: family.map(Into::into),
            font_size_bits: font_size.to_bits(),
            weight,
            italic,
            metrics,
        };
        if self.cache.len() >= MAX_CACHE_ENTRIES {
            self.cache.clear();
        }
        self.cache.push(cached);
        metrics
    }

    fn refresh_cache_generation(&mut self) {
        let generation = font_generation();
        if generation != self.font_generation {
            self.font_system = FontSystem::new();
            self.paragraph = JianMeasure::new();
            self.cache.clear();
            self.font_generation = generation;
        }
    }

    fn compute(
        &mut self,
        text: &str,
        font_size: f32,
        family: Option<&str>,
        weight: u16,
        italic: bool,
    ) -> TextMetrics {
        let size = sanitize_size(font_size);
        let runs = [StyledRun {
            text: if text.is_empty() { " " } else { text },
            font_family: family,
            font_size: size,
            font_weight: weight,
            font_style: if italic {
                FontStyleKind::Italic
            } else {
                FontStyleKind::Normal
            },
            letter_spacing: 0.0,
        }];
        let line = self.paragraph.measure(&MeasureRequest {
            runs: &runs,
            line_height: 0.0,
            max_width: None,
        });
        let width = if text.is_empty() { 0.0 } else { line.width };
        let Some((ink_top, ink_bottom)) =
            self.baseline_relative_ink_bounds(text, size, family, weight, italic)
        else {
            return TextMetrics {
                width,
                line_height: line.height,
                baseline: line.baseline,
                ink_top: 0.0,
                ink_bottom: line.height,
            };
        };

        TextMetrics {
            width,
            line_height: line.height,
            baseline: line.baseline,
            ink_top: line.baseline + ink_top,
            ink_bottom: line.baseline + ink_bottom,
        }
    }

    fn baseline_relative_ink_bounds(
        &mut self,
        text: &str,
        font_size: f32,
        family: Option<&str>,
        weight: u16,
        italic: bool,
    ) -> Option<(f32, f32)> {
        if text.chars().all(char::is_whitespace) {
            return None;
        }
        let runs = [StyledRun {
            text,
            font_family: family,
            font_size,
            font_weight: weight,
            font_style: if italic {
                FontStyleKind::Italic
            } else {
                FontStyleKind::Normal
            },
            letter_spacing: 0.0,
        }];
        let layout = self.shaper.shape(
            &mut self.font_system,
            &ParagraphSpec {
                runs: &runs,
                line_height: 0.0,
                max_width: None,
                align: TextAlign::Start,
                quantize: false,
            },
        );
        let mut ink_top = f32::INFINITY;
        let mut ink_bottom = f32::NEG_INFINITY;
        for line in layout.lines() {
            for shaped_run in &line.runs {
                for glyph in &shaped_run.glyphs {
                    let req = RasterRequest {
                        font: &shaped_run.font,
                        glyph_id: glyph.id,
                        font_size: shaped_run.font_size,
                        normalized_coords: &shaped_run.normalized_coords,
                        synthetic_bold: shaped_run.synthetic_bold,
                        synthetic_italic_skew: shaped_run.synthetic_italic_skew,
                        subpixel_bin: SubpixelBin::Zero,
                        hint: false,
                    };
                    let Ok(raster) = self.rasterizer.rasterize(&req) else {
                        continue;
                    };
                    if raster.height == 0 {
                        continue;
                    }
                    let top = -(raster.top as f32);
                    let bottom = top + raster.height as f32;
                    ink_top = ink_top.min(top);
                    ink_bottom = ink_bottom.max(bottom);
                }
            }
        }
        (ink_top.is_finite() && ink_bottom.is_finite() && ink_bottom >= ink_top)
            .then_some((ink_top, ink_bottom))
    }

    #[cfg(test)]
    pub(super) fn cache_len(&self) -> usize {
        self.cache.len()
    }
}

fn sanitize_size(font_size: f32) -> f32 {
    if font_size.is_finite() && font_size > 0.0 {
        font_size
    } else {
        12.0
    }
}
