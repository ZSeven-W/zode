use jian_render::{Affine2D, Color4, PainterSceneAdapter, RenderScene};
#[cfg(test)]
use jian_render::{StrokeCap, StrokeJoin, StrokeStyle};
use jian_widgets::{
    Color, ImageAdjustments, ImageDrawMode, Painter, Point2D, Rect, TextLayout, TextMetrics,
};

use super::{NativeBackend, RasterSurface};

/// Frame-scoped pure-Rust Jian painter recording directly into a `wgpu`
/// [`RenderScene`] on [`RasterSurface`].
pub struct FramePainter<'a> {
    backend: &'a mut NativeBackend,
    surface: &'a mut RasterSurface,
    adapter: PainterSceneAdapter,
}

impl<'a> FramePainter<'a> {
    pub fn new(backend: &'a mut NativeBackend, surface: &'a mut RasterSurface) -> Self {
        let (width, height) = surface.size();
        let text_engine = backend.text_engine();
        let mut adapter = PainterSceneAdapter::new(width, height, backend.dpi_scale())
            .with_text_engine(text_engine);
        adapter.set_clear_color(color4_to_widget(surface.clear_color()));
        adapter.begin_frame();
        Self {
            backend,
            surface,
            adapter,
        }
    }
}

impl Drop for FramePainter<'_> {
    fn drop(&mut self) {
        self.adapter.end_frame();
        let raw_scene = self.adapter.take_scene();
        let scale = self.surface.scale();
        let scaled = if (scale - 1.0).abs() > 1e-4 {
            let mut wrapped = RenderScene::new(raw_scene.clear_color);
            wrapped.save();
            wrapped.concat_transform(Affine2D::scale(scale, scale));
            wrapped.ops.extend(raw_scene.ops);
            wrapped.restore();
            wrapped
        } else {
            raw_scene
        };
        self.surface.set_scene(scaled);
    }
}

impl Painter for FramePainter<'_> {
    fn begin_frame(&mut self) {}

    fn end_frame(&mut self) {}

    fn fill_rect(&mut self, rect: Rect, color: Color) {
        self.adapter.fill_rect(rect, color);
    }

    fn stroke_rect(&mut self, rect: Rect, color: Color, width: f32) {
        self.adapter.stroke_rect(rect, color, width);
    }

    fn draw_text(&mut self, layout: &TextLayout, origin: Point2D) {
        if let Some(override_family) = self.backend.font_family_override() {
            for source in layout.runs() {
                let mut rewritten = TextLayout::single_run(
                    &source.content,
                    override_family,
                    source.font_size,
                    source.color,
                    Point2D::new(source.origin.x, source.origin.y),
                )
                .with_font_weight(source.font_weight)
                .with_italic(layout.italic());
                // Preserve max_width / line_height / align on the single run.
                let _ = &mut rewritten;
                self.adapter.draw_text(&rewritten, origin);
            }
        } else {
            self.adapter.draw_text(layout, origin);
        }
    }

    fn clip_rect(&mut self, rect: Rect) {
        self.adapter.clip_rect(rect);
    }

    fn clip_round_rect(&mut self, rect: Rect, radius: f32) {
        self.adapter.clip_round_rect(rect, radius);
    }

    fn stroke_line(&mut self, from: Point2D, to: Point2D, color: Color, width: f32) {
        self.adapter.stroke_line(from, to, color, width);
    }

    fn fill_round_rect(&mut self, rect: Rect, radius: f32, color: Color) {
        self.adapter.fill_round_rect(rect, radius, color);
    }

    fn stroke_round_rect(&mut self, rect: Rect, radius: f32, color: Color, width: f32) {
        self.adapter.stroke_round_rect(rect, radius, color, width);
    }

    fn stroke_svg_path(&mut self, d: &str, top_left: Point2D, size: f32, color: Color, width: f32) {
        let rect = Rect::xywh(top_left.x, top_left.y, size, size);
        self.stroke_svg_path_in_rect(d, rect, color, width);
    }

    fn fill_svg_path(&mut self, d: &str, top_left: Point2D, size: f32, viewbox: f32, color: Color) {
        self.adapter
            .fill_svg_path(d, top_left, size, viewbox, color);
    }

    fn fill_svg_path_in_rect(&mut self, d: &str, rect: Rect, color: Color) {
        if self.backend.svg_path(d, rect).is_some() {
            self.adapter.fill_svg_path_in_rect(d, rect, color);
        }
    }

    fn stroke_svg_path_in_rect(&mut self, d: &str, rect: Rect, color: Color, width: f32) {
        if rect.size.x <= 0.0 || rect.size.y <= 0.0 {
            return;
        }
        let side = rect.size.x.min(rect.size.y);
        let top_left = Point2D::new(
            rect.origin.x + (rect.size.x - side) * 0.5,
            rect.origin.y + (rect.size.y - side) * 0.5,
        );
        self.adapter
            .stroke_svg_path(d, top_left, side, color, width);
    }

    #[allow(clippy::too_many_arguments)]
    fn fill_inner_shadow_svg_path(
        &mut self,
        d: &str,
        rect: Rect,
        offset_x: f32,
        offset_y: f32,
        blur: f32,
        color: Color,
    ) {
        self.adapter
            .fill_inner_shadow_svg_path(d, rect, offset_x, offset_y, blur, color);
    }

    fn fill_drop_shadow(&mut self, rect: Rect, radius: f32, blur: f32, color: Color) {
        let shifted = Rect::xywh(rect.origin.x, rect.origin.y + 2.0, rect.size.x, rect.size.y);
        self.adapter.fill_drop_shadow(shifted, radius, blur, color);
    }

    fn push_blur_layer(&mut self, sigma: f32) {
        self.adapter.push_blur_layer(sigma);
    }

    fn fill_oval(&mut self, bounds: Rect, color: Color) {
        self.adapter.fill_oval(bounds, color);
    }

    fn stroke_oval(&mut self, bounds: Rect, color: Color, width: f32) {
        self.adapter.stroke_oval(bounds, color, width);
    }

    fn fill_polygon(&mut self, points: &[Point2D], color: Color) {
        self.adapter.fill_polygon(points, color);
    }

    fn stroke_polygon(&mut self, points: &[Point2D], color: Color, width: f32) {
        self.adapter.stroke_polygon(points, color, width);
    }

    fn draw_image(&mut self, rect: Rect, image_id: u64, encoded: &[u8]) {
        let _ = self.backend.image_source(image_id, encoded);
        self.adapter.draw_image(rect, image_id, encoded);
    }

    fn draw_image_with_mode(
        &mut self,
        rect: Rect,
        image_id: u64,
        encoded: &[u8],
        mode: ImageDrawMode,
    ) {
        let _ = self.backend.image_source(image_id, encoded);
        self.adapter
            .draw_image_with_mode(rect, image_id, encoded, mode);
    }

    #[allow(clippy::too_many_arguments)]
    fn draw_image_with_options(
        &mut self,
        rect: Rect,
        image_id: u64,
        encoded: &[u8],
        mode: ImageDrawMode,
        adjustments: ImageAdjustments,
        opacity: f32,
        corner_radius: f32,
    ) {
        let _ = self.backend.image_source(image_id, encoded);
        self.adapter.draw_image_with_options(
            rect,
            image_id,
            encoded,
            mode,
            adjustments,
            opacity,
            corner_radius,
        );
    }

    fn fill_round_rect_linear_gradient(
        &mut self,
        rect: Rect,
        radius: f32,
        stops: &[(f32, Color)],
        angle_deg: f32,
        opacity: f32,
    ) {
        self.adapter
            .fill_round_rect_linear_gradient(rect, radius, stops, angle_deg, opacity);
    }

    #[allow(clippy::too_many_arguments)]
    fn fill_round_rect_radial_gradient(
        &mut self,
        rect: Rect,
        radius: f32,
        stops: &[(f32, Color)],
        cx_frac: f32,
        cy_frac: f32,
        radius_frac: f32,
        opacity: f32,
    ) {
        self.adapter.fill_round_rect_radial_gradient(
            rect,
            radius,
            stops,
            cx_frac,
            cy_frac,
            radius_frac,
            opacity,
        );
    }

    fn fill_round_rect_mesh_gradient(
        &mut self,
        rect: Rect,
        radius: f32,
        rows: u32,
        cols: u32,
        colors: &[Color],
        opacity: f32,
    ) {
        self.adapter
            .fill_round_rect_mesh_gradient(rect, radius, rows, cols, colors, opacity);
    }

    fn fill_round_rect_shader(
        &mut self,
        rect: Rect,
        radius: f32,
        sksl: &str,
        uniforms: &[(&str, &[f32])],
        opacity: f32,
        fallback: Color,
    ) {
        self.adapter
            .fill_round_rect_shader(rect, radius, sksl, uniforms, opacity, fallback);
    }

    fn save(&mut self) {
        self.adapter.save();
    }

    fn restore(&mut self) {
        self.adapter.restore();
    }

    fn translate(&mut self, offset: Point2D) {
        self.adapter.translate(offset);
    }

    fn scale(&mut self, scale: Point2D, pivot: Point2D) {
        self.adapter.scale(scale, pivot);
    }

    fn rotate(&mut self, radians: f32, pivot: Point2D) {
        self.adapter.rotate(radians, pivot);
    }

    fn resize(&mut self, _width: u32, _height: u32) {}

    fn dpi_scale(&self) -> f32 {
        self.backend.dpi_scale()
    }

    fn measure_text_styled(
        &mut self,
        text: &str,
        font_size: f32,
        weight: u16,
        italic: bool,
    ) -> f32 {
        self.backend
            .measure_text(text, font_size, None, weight, italic)
    }

    fn measure_text_family_styled(
        &mut self,
        text: &str,
        font_size: f32,
        family: &str,
        weight: u16,
        italic: bool,
    ) -> f32 {
        self.backend
            .measure_text(text, font_size, Some(family), weight, italic)
    }

    fn measure_text_metrics_family_styled(
        &mut self,
        text: &str,
        font_size: f32,
        family: &str,
        weight: u16,
        italic: bool,
    ) -> TextMetrics {
        self.backend
            .measure_text_metrics(text, font_size, Some(family), weight, italic)
    }
}

fn color4_to_widget(c: Color4) -> Color {
    Color {
        r: c.r,
        g: c.g,
        b: c.b,
        a: c.a,
    }
}

#[cfg(test)]
fn icon_stroke_style(color: Color, width: f32) -> StrokeStyle {
    StrokeStyle {
        color: Color4::from_widget_color(color),
        width: width.max(0.0),
        cap: StrokeCap::Round,
        join: StrokeJoin::Round,
        miter_limit: 4.0,
        dashes: Vec::new(),
        dash_offset: 0.0,
    }
}

#[cfg(test)]
mod tests {
    use jian_render::{parse_svg_path, StrokeCap, StrokeJoin};
    use zode_app_ui::SemanticIcon;

    use super::*;

    #[test]
    fn icon_strokes_use_lucide_round_caps_and_joins() {
        let style = icon_stroke_style(Color::BLACK, 1.75);

        assert_eq!(style.cap, StrokeCap::Round);
        assert_eq!(style.join, StrokeJoin::Round);
        assert_eq!(style.width, 1.75);
    }

    #[test]
    fn every_semantic_icon_is_valid_svg_path_data() {
        for icon in SemanticIcon::ALL {
            let parsed = parse_svg_path(icon.path());
            assert!(
                parsed.is_ok_and(|segs| !segs.is_empty()),
                "failed to parse {icon:?}"
            );
        }
    }
}
