use std::io::Cursor;
use std::sync::{Mutex, OnceLock};

use image::{DynamicImage, ImageFormat, RgbaImage};
use jian_gpu::{GpuConfig, GpuContext, OffscreenTarget};
use jian_render::{Color4, GpuRenderer, RenderScene};
use jian_widgets::Color;

use super::RenderError;

struct SharedOffscreenGpu {
    ctx: GpuContext,
    renderer: GpuRenderer,
    target: Option<OffscreenTarget>,
}

impl SharedOffscreenGpu {
    fn new() -> Result<Self, String> {
        let mut config = GpuConfig::headless();
        config.label = "zode-app-offscreen-wgpu".to_owned();
        let ctx = GpuContext::new_headless(config).map_err(|err| err.to_string())?;
        let renderer = GpuRenderer::new(&ctx);
        Ok(Self {
            ctx,
            renderer,
            target: None,
        })
    }

    fn render_rgba8(
        &mut self,
        width: u32,
        height: u32,
        scene: &RenderScene,
    ) -> Result<Vec<u8>, String> {
        if self.ctx.is_device_lost() {
            self.ctx.recover().map_err(|err| err.to_string())?;
            self.renderer.sync_epoch(&self.ctx);
            self.target = None;
        }
        let needs_target = self.target.as_ref().is_none_or(|target| {
            target.width() != width
                || target.height() != height
                || target.device_epoch() != self.ctx.device_epoch()
        });
        if needs_target {
            let target =
                OffscreenTarget::new(&self.ctx, width, height).map_err(|err| err.to_string())?;
            self.target = Some(target);
        }
        let target = self.target.as_ref().expect("offscreen target allocated");
        self.renderer
            .render_to_offscreen(&self.ctx, target, scene)
            .map_err(|err| err.to_string())?;
        target
            .readback_rgba8(&self.ctx)
            .map_err(|err| err.to_string())
    }
}

fn shared_offscreen_gpu() -> &'static Mutex<Option<SharedOffscreenGpu>> {
    static GPU: OnceLock<Mutex<Option<SharedOffscreenGpu>>> = OnceLock::new();
    GPU.get_or_init(|| Mutex::new(None))
}

fn render_scene_offscreen_rgba8(
    width: u32,
    height: u32,
    scene: &RenderScene,
) -> Result<Vec<u8>, String> {
    let mut guard = shared_offscreen_gpu()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    if guard.is_none() {
        *guard = Some(SharedOffscreenGpu::new()?);
    }
    guard
        .as_mut()
        .expect("shared offscreen GPU initialized")
        .render_rgba8(width, height, scene)
}

/// Pure-Rust `wgpu`-backed render surface used by snapshots, golden tests,
/// live presentation, and macOS vibrancy compositing.
pub struct RasterSurface {
    width: u32,
    height: u32,
    clear_color: Color4,
    scale: f32,
    scene: RenderScene,
    rendered_rgba8: Option<Vec<u8>>,
}

impl RasterSurface {
    pub fn new(width: u32, height: u32) -> Result<Self, RenderError> {
        let width_i32 = i32::try_from(width).map_err(|_| RenderError::DimensionsTooLarge)?;
        let height_i32 = i32::try_from(height).map_err(|_| RenderError::DimensionsTooLarge)?;
        if width_i32 <= 0 || height_i32 <= 0 {
            return Err(RenderError::InvalidDimensions);
        }
        Ok(Self {
            width,
            height,
            clear_color: Color4::TRANSPARENT,
            scale: 1.0,
            scene: RenderScene::new(Color4::TRANSPARENT),
            rendered_rgba8: None,
        })
    }

    pub fn clear(&mut self, color: Color) {
        let clear = Color4::from_widget_color(color);
        self.clear_color = clear;
        self.scale = 1.0;
        self.scene = RenderScene::new(clear);
        self.rendered_rgba8 = None;
    }

    pub fn set_scale(&mut self, scale: f32) {
        self.scale = if scale.is_finite() && scale > 0.0 {
            scale
        } else {
            1.0
        };
    }

    pub(crate) fn scale(&self) -> f32 {
        self.scale
    }

    pub(crate) fn clear_color(&self) -> Color4 {
        self.clear_color
    }

    pub(crate) fn scene(&self) -> &RenderScene {
        &self.scene
    }

    pub(crate) fn set_scene(&mut self, scene: RenderScene) {
        self.scene = scene;
        self.rendered_rgba8 = None;
    }

    pub fn encode_png(&mut self) -> Result<Vec<u8>, RenderError> {
        let rgba8 = self.ensure_rendered_rgba8().ok_or(RenderError::PngEncode)?;
        let mut straight = rgba8.to_vec();
        unpremultiply_rgba8(&mut straight);
        let image =
            RgbaImage::from_raw(self.width, self.height, straight).ok_or(RenderError::PngEncode)?;
        let mut cursor = Cursor::new(Vec::new());
        DynamicImage::ImageRgba8(image)
            .write_to(&mut cursor, ImageFormat::Png)
            .map_err(|_| RenderError::PngEncode)?;
        Ok(cursor.into_inner())
    }

    pub fn read_rgba8(&mut self, buffer: &mut [u8]) -> bool {
        let Some(rgba8) = self.ensure_rendered_rgba8() else {
            return false;
        };
        if buffer.len() != rgba8.len() {
            return false;
        }
        buffer.copy_from_slice(rgba8);
        true
    }

    /// Copy the premultiplied sRGB `RGBA8` raster into packed `0x00RRGGBB`
    /// words, honoring the surface's full row stride when `present_width` or
    /// `present_height` is smaller than the allocated surface.
    pub fn copy_rgb_to(
        &mut self,
        output: &mut [u32],
        present_width: u32,
        present_height: u32,
    ) -> bool {
        let Some((stride_pixels, pixels)) = self.present_pixels(present_width, present_height)
        else {
            return false;
        };
        let (present_width, present_height) = (present_width as usize, present_height as usize);
        if output.len() != present_width * present_height {
            return false;
        }
        for row in 0..present_height {
            let src_start = row * stride_pixels * 4;
            let src_row = &pixels[src_start..src_start + present_width * 4];
            let dst_row = &mut output[row * present_width..(row + 1) * present_width];
            for (target, source) in dst_row.iter_mut().zip(src_row.chunks_exact(4)) {
                *target = (u32::from(source[0]) << 16)
                    | (u32::from(source[1]) << 8)
                    | u32::from(source[2]);
            }
        }
        true
    }

    /// Copy premultiplied sRGB `RGBA8` pixels into Core Graphics premultiplied
    /// `BGRA8` bytes (`PremultipliedFirst | Order32Little`).
    pub fn copy_bgra_premultiplied_to(
        &mut self,
        output: &mut [u8],
        present_width: u32,
        present_height: u32,
    ) -> bool {
        let Some((stride_pixels, pixels)) = self.present_pixels(present_width, present_height)
        else {
            return false;
        };
        let (present_width, present_height) = (present_width as usize, present_height as usize);
        if output.len() != present_width * present_height * 4 {
            return false;
        }
        for row in 0..present_height {
            let src_start = row * stride_pixels * 4;
            let src_row = &pixels[src_start..src_start + present_width * 4];
            let dst_start = row * present_width * 4;
            let dst_row = &mut output[dst_start..dst_start + present_width * 4];
            for (target, source) in dst_row.chunks_exact_mut(4).zip(src_row.chunks_exact(4)) {
                target[0] = source[2];
                target[1] = source[1];
                target[2] = source[0];
                target[3] = source[3];
            }
        }
        true
    }

    fn ensure_rendered_rgba8(&mut self) -> Option<&[u8]> {
        if self.rendered_rgba8.is_none() {
            let pixels = render_scene_offscreen_rgba8(self.width, self.height, &self.scene).ok()?;
            self.rendered_rgba8 = Some(pixels);
        }
        self.rendered_rgba8.as_deref()
    }

    fn present_pixels(
        &mut self,
        present_width: u32,
        present_height: u32,
    ) -> Option<(usize, &[u8])> {
        if present_width == 0 || present_height == 0 {
            return None;
        }
        let (surface_width, surface_height) = self.size();
        if present_width > surface_width || present_height > surface_height {
            return None;
        }
        let stride_pixels = surface_width as usize;
        let pixels = self.ensure_rendered_rgba8()?;
        let required_bytes = (stride_pixels.saturating_mul(present_height as usize - 1)
            + present_width as usize)
            * 4;
        if pixels.len() < required_bytes {
            return None;
        }
        Some((stride_pixels, pixels))
    }

    pub fn size(&self) -> (u32, u32) {
        (self.width, self.height)
    }
}

fn unpremultiply_rgba8(rgba: &mut [u8]) {
    for px in rgba.chunks_exact_mut(4) {
        let a = px[3];
        if a == 0 {
            px[0] = 0;
            px[1] = 0;
            px[2] = 0;
        } else if a < 255 {
            let a_u16 = u16::from(a);
            let half = a_u16 / 2;
            px[0] = ((u16::from(px[0]) * 255 + half) / a_u16).min(255) as u8;
            px[1] = ((u16::from(px[1]) * 255 + half) / a_u16).min(255) as u8;
            px[2] = ((u16::from(px[2]) * 255 + half) / a_u16).min(255) as u8;
        }
    }
}

#[cfg(test)]
mod tests {
    use jian_widgets::{Color, Painter, Rect};

    use super::RasterSurface;
    use crate::render::{FramePainter, NativeBackend};

    #[test]
    fn native_raster_copies_into_packed_rgb_words() {
        let mut surface = RasterSurface::new(3, 2).expect("surface");
        surface.clear(Color::rgb_u8(0x12, 0x34, 0x56));
        let mut output = vec![0; 6];

        assert!(surface.copy_rgb_to(&mut output, 3, 2));
        assert_eq!(output, vec![0x0012_3456; 6]);
    }

    #[test]
    fn direct_rgb_copy_matches_rgba_readback_for_odd_width_and_blending() {
        let mut surface = RasterSurface::new(5, 3).expect("surface");
        surface.clear(Color::WHITE);
        let mut backend = NativeBackend::new(1.0);
        {
            let mut painter = FramePainter::new(&mut backend, &mut surface);
            painter.fill_rect(
                Rect::xywh(1.0, 0.0, 3.0, 2.0),
                Color {
                    r: 0.2,
                    g: 0.6,
                    b: 0.9,
                    a: 0.45,
                },
            );
        }

        let mut rgba = vec![0; 5 * 3 * 4];
        let mut direct = vec![0; 5 * 3];
        assert!(surface.read_rgba8(&mut rgba));
        assert!(surface.copy_rgb_to(&mut direct, 5, 3));

        let expected = rgba
            .chunks_exact(4)
            .map(|pixel| {
                (u32::from(pixel[0]) << 16) | (u32::from(pixel[1]) << 8) | u32::from(pixel[2])
            })
            .collect::<Vec<_>>();
        assert_eq!(direct, expected);
    }

    #[test]
    fn bgra_copy_preserves_premultiplied_alpha() {
        let mut surface = RasterSurface::new(6, 4).expect("surface");
        surface.clear(Color::TRANSPARENT);
        let mut backend = NativeBackend::new(1.0);
        {
            let mut painter = FramePainter::new(&mut backend, &mut surface);
            painter.fill_rect(
                Rect::xywh(0.0, 0.0, 3.0, 4.0),
                Color {
                    r: 128.0 / 255.0,
                    g: 64.0 / 255.0,
                    b: 32.0 / 255.0,
                    a: 0.5,
                },
            );
        }
        let mut output = vec![0; 6 * 4 * 4];

        assert!(surface.copy_bgra_premultiplied_to(&mut output, 6, 4));
        // Sample an interior painted pixel (1, 1) and an untouched right-half pixel (5, 1).
        let painted = &output[(6 + 1) * 4..(6 + 2) * 4];
        let untouched = &output[(6 + 5) * 4..(6 + 6) * 4];
        assert!(
            painted[3].abs_diff(128) <= 1,
            "expected alpha ~128, got {painted:?}"
        );
        assert_eq!(untouched, [0, 0, 0, 0]);
        assert!(
            painted[0] <= 17,
            "blue must remain premultiplied: {painted:?}"
        );
        assert!(
            painted[1] <= 33,
            "green must remain premultiplied: {painted:?}"
        );
        assert!(
            painted[2] <= 65,
            "red must remain premultiplied: {painted:?}"
        );
    }

    #[test]
    fn bgra_copy_keeps_opaque_main_rgb_exact() {
        let mut surface = RasterSurface::new(1, 1).expect("surface");
        surface.clear(Color::rgb_u8(0x12, 0x34, 0x56));
        let mut output = vec![0; 4];

        assert!(surface.copy_bgra_premultiplied_to(&mut output, 1, 1));
        assert_eq!(output, [0x56, 0x34, 0x12, 0xff]);
    }

    #[test]
    fn rgb_copy_from_oversized_surface_only_reads_the_present_sub_rect() {
        let mut surface = RasterSurface::new(8, 8).expect("surface");
        surface.clear(Color::rgb_u8(0xaa, 0xaa, 0xaa));
        let mut backend = NativeBackend::new(1.0);
        {
            let mut painter = FramePainter::new(&mut backend, &mut surface);
            painter.fill_rect(Rect::xywh(0.0, 0.0, 5.0, 4.0), Color::rgb_u8(0, 0xff, 0));
        }

        let mut output = vec![0u32; 5 * 4];
        assert!(surface.copy_rgb_to(&mut output, 5, 4));
        assert!(
            output.iter().all(|&pixel| pixel == 0x0000_ff00),
            "expected pure green sub-rect, got {output:?}"
        );
    }

    #[test]
    fn bgra_copy_from_oversized_surface_only_reads_the_present_sub_rect() {
        let mut surface = RasterSurface::new(8, 8).expect("surface");
        surface.clear(Color::rgb_u8(0xaa, 0xaa, 0xaa));
        let mut backend = NativeBackend::new(1.0);
        {
            let mut painter = FramePainter::new(&mut backend, &mut surface);
            painter.fill_rect(Rect::xywh(0.0, 0.0, 5.0, 4.0), Color::rgb_u8(0, 0xff, 0));
        }

        let mut output = vec![0u8; 5 * 4 * 4];
        assert!(surface.copy_bgra_premultiplied_to(&mut output, 5, 4));
        assert!(
            output
                .chunks_exact(4)
                .all(|pixel| pixel == [0x00, 0xff, 0x00, 0xff]),
            "expected pure opaque green sub-rect, got {output:?}"
        );
    }

    #[test]
    fn copy_rejects_present_size_larger_than_the_allocated_surface() {
        let mut surface = RasterSurface::new(4, 4).expect("surface");
        surface.clear(Color::WHITE);
        let mut rgb_output = vec![0u32; 5 * 4];
        let mut bgra_output = vec![0u8; 5 * 4 * 4];

        assert!(!surface.copy_rgb_to(&mut rgb_output, 5, 4));
        assert!(!surface.copy_bgra_premultiplied_to(&mut bgra_output, 5, 4));
    }
}
