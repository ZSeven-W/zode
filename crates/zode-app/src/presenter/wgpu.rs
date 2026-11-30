use std::sync::Arc;

use jian_gpu::{GpuConfig, GpuContext, GpuError, PhysicalSize, SurfaceSlot};
use jian_render::GpuRenderer;
use winit::{
    raw_window_handle::{HasDisplayHandle, HasWindowHandle},
    window::Window,
};

use crate::render::RasterSurface;

use super::PresentationFrame;

/// Pure-Rust `wgpu` swapchain presenter backed by `jian-gpu` (`GpuContext` +
/// `SurfaceSlot`) and `jian-render` (`GpuRenderer`).
pub(crate) struct WgpuPresenter {
    window: Arc<Window>,
    ctx: GpuContext,
    slot: SurfaceSlot,
    renderer: GpuRenderer,
    size: Option<(u32, u32)>,
}

impl WgpuPresenter {
    pub(super) fn new(window: Arc<Window>) -> Result<Self, String> {
        let config = GpuConfig {
            label: "zode-app-wgpu".to_owned(),
            ..GpuConfig::default()
        };
        let ctx = GpuContext::new_headless(config).map_err(|err| err.to_string())?;
        let inner = window.inner_size();
        let initial_size = PhysicalSize::new(inner.width.max(1), inner.height.max(1));
        let scale = window.scale_factor() as f32;

        let mut slot = SurfaceSlot::new();
        attach_window_surface(&ctx, &mut slot, &window, initial_size, scale)?;
        let renderer = GpuRenderer::new(&ctx);

        Ok(Self {
            window,
            ctx,
            slot,
            renderer,
            size: Some((initial_size.width, initial_size.height)),
        })
    }

    pub(super) fn present(
        &mut self,
        raster: &mut RasterSurface,
        frame: PresentationFrame,
    ) -> Result<(), String> {
        let pw = frame.physical_width.max(1);
        let ph = frame.physical_height.max(1);
        let scale = frame.scale_factor as f32;
        let physical = PhysicalSize::new(pw, ph);

        if self.ctx.is_device_lost() {
            self.ctx.recover().map_err(|err| err.to_string())?;
            self.renderer.sync_epoch(&self.ctx);
            self.slot.detach_surface();
            attach_window_surface(&self.ctx, &mut self.slot, &self.window, physical, scale)?;
            self.size = Some((pw, ph));
        } else if self.size != Some((pw, ph)) {
            self.slot
                .resize(&self.ctx, physical, scale)
                .map_err(|err| err.to_string())?;
            self.size = Some((pw, ph));
        }

        let swap_frame = match self.slot.acquire_frame(&self.ctx) {
            Ok(f) => f,
            Err(GpuError::SurfaceOutdated | GpuError::SurfaceLost) => {
                self.slot
                    .resize(&self.ctx, physical, scale)
                    .map_err(|err| err.to_string())?;
                self.slot
                    .acquire_frame(&self.ctx)
                    .map_err(|err| err.to_string())?
            }
            Err(err) => return Err(err.to_string()),
        };

        let render_view = self.slot.msaa_view().unwrap_or(&swap_frame.color_view);
        let resolve_view = if self.slot.msaa_view().is_some() {
            Some(&swap_frame.color_view)
        } else {
            None
        };
        let ds_view = self
            .slot
            .depth_stencil_view()
            .ok_or_else(|| "wgpu presenter depth-stencil view missing".to_owned())?;

        self.renderer
            .render_to_views(
                &self.ctx,
                &swap_frame.output.texture,
                &swap_frame.color_view,
                render_view,
                resolve_view,
                ds_view,
                (
                    swap_frame.physical_size.width,
                    swap_frame.physical_size.height,
                ),
                swap_frame.view_format.to_wgpu(),
                self.slot.sample_count(),
                raster.scene(),
            )
            .map_err(|err| err.to_string())?;

        self.window.pre_present_notify();
        swap_frame.present();
        Ok(())
    }
}

fn attach_window_surface(
    ctx: &GpuContext,
    slot: &mut SurfaceSlot,
    window: &Arc<Window>,
    size: PhysicalSize,
    scale: f32,
) -> Result<(), String> {
    let raw_window = window
        .window_handle()
        .map_err(|err| err.to_string())?
        .as_raw();
    let raw_display = window
        .display_handle()
        .map_err(|err| err.to_string())?
        .as_raw();
    // SAFETY: `WgpuPresenter` retains `Arc<Window>` for the entire lifetime of
    // `SurfaceSlot`, so the raw window and display handles stay valid.
    unsafe { slot.attach_surface(ctx, raw_window, raw_display, size, scale) }
        .map_err(|err| err.to_string())
}
