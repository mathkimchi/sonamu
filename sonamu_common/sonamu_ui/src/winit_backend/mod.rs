//! The display: a window (`UIDisplay`, winit) or the monitors directly (`drm`), both drawn with wgpu

use crate::{
    display_units::DisplayContainerSize,
    ui_element::{Cursor, CursorAreas, PrimitiveScene},
    winit_backend::{
        rendering::{ImageRenderer, RectangleRenderer, Vertex},
        text::TextRenderer,
        ui_event::{KeyModifiers, UIEvent},
    },
};
use calloop::channel::Sender;
use smithay::reexports::winit::{
    event_loop::EventLoopProxy, platform::wayland::EventLoopBuilderExtWayland as _, window::Window,
};
use sonamu_sync::TrackedEncapsulatedLock;
use std::sync::{Arc, atomic::AtomicBool};
use wgpu::{
    CompositeAlphaMode, PresentMode, SurfaceConfiguration, TextureFormat, TextureUsages,
    util::DeviceExt as _,
};

pub mod drm;
pub mod layout;
mod rendering;
mod text;
pub mod ui_event;
mod winit_impls;

struct WgpuData {
    device: wgpu::Device,
    queue: wgpu::Queue,
    /// `None` when drawing into textures instead (`UIDisplay::draw_to`, eg DRM's scanout buffers)
    surface: Option<wgpu::Surface<'static>>,
    /// Its format is the one drawn in
    surface_config: SurfaceConfiguration,

    image_cache: rendering::ImageCache,
    instances: rendering::Instances,

    rectangle_renderer: RectangleRenderer,
    image_renderer: ImageRenderer,
    /// Text and char grids
    text_renderer: TextRenderer,

    vertex_buffer: wgpu::Buffer,

    profile: crate::profile::Profile,
    gpu_timer: Option<crate::profile::GpuTimer>,
}
impl WgpuData {
    fn new(
        surface: wgpu::Surface<'static>,
        physical_size: DisplayContainerSize,
        device: wgpu::Device,
        queue: wgpu::Queue,
        adapter: &wgpu::Adapter,
    ) -> Self {
        // Set up surface; a DRM display may not support the window's format or alpha
        let capabilities = surface.get_capabilities(adapter);
        let swapchain_format = [TextureFormat::Bgra8UnormSrgb, TextureFormat::Rgba8UnormSrgb]
            .into_iter()
            .find(|format| capabilities.formats.contains(format))
            .or_else(|| capabilities.formats.first().copied())
            .unwrap_or(TextureFormat::Bgra8UnormSrgb);
        let alpha_mode = if capabilities
            .alpha_modes
            .contains(&CompositeAlphaMode::PreMultiplied)
        {
            // is a simple way of dealing with transparency
            CompositeAlphaMode::PreMultiplied
        } else {
            CompositeAlphaMode::Auto
        };
        // copying out is only needed for screen capture
        let usage =
            TextureUsages::RENDER_ATTACHMENT | (capabilities.usages & TextureUsages::COPY_SRC);
        let surface_config = SurfaceConfiguration {
            usage,
            format: swapchain_format,
            // wgpu panics on a zero-sized surface
            width: physical_size.width.max(1),
            height: physical_size.height.max(1),
            present_mode: PresentMode::Fifo,
            alpha_mode,
            view_formats: vec![],
            desired_maximum_frame_latency: 2,
        };

        surface.configure(&device, &surface_config);
        Self::with_config(Some(surface), surface_config, device, queue)
    }

    /// For drawing into textures of `format` (`UIDisplay::draw_to`)
    fn offscreen(format: TextureFormat, device: wgpu::Device, queue: wgpu::Queue) -> Self {
        let surface_config = SurfaceConfiguration {
            usage: TextureUsages::RENDER_ATTACHMENT,
            format,
            width: 1,
            height: 1,
            present_mode: PresentMode::Fifo,
            alpha_mode: CompositeAlphaMode::Auto,
            view_formats: vec![],
            desired_maximum_frame_latency: 2,
        };
        Self::with_config(None, surface_config, device, queue)
    }

    fn with_config(
        surface: Option<wgpu::Surface<'static>>,
        surface_config: SurfaceConfiguration,
        device: wgpu::Device,
        queue: wgpu::Queue,
    ) -> Self {
        let rectangle_renderer = RectangleRenderer::new(&device, &surface_config);
        let image_renderer = ImageRenderer::new(&device, &surface_config);
        let text_renderer = TextRenderer::new(&device, surface_config.format);

        let vertex_buffer = device.create_buffer_init(&wgpu::util::BufferInitDescriptor {
            label: Some("Vertex Buffer"),
            contents: bytemuck::cast_slice(Vertex::VERTICES),
            usage: wgpu::BufferUsages::VERTEX,
        });
        let gpu_timer = crate::profile::GpuTimer::new(&device, &queue);
        Self {
            device,
            queue,
            surface,
            surface_config,
            image_cache: rendering::ImageCache::default(),
            instances: rendering::Instances::default(),
            rectangle_renderer,
            image_renderer,
            text_renderer,
            vertex_buffer,
            profile: crate::profile::Profile::new("renderer"),
            gpu_timer,
        }
    }
}

/// Data needed to connect to winit.
pub struct WinitData {
    wgpu_data: WgpuData,

    // Make sure that the winit window is last in the struct so that
    // it is dropped after the wgpu surface is dropped, otherwise the
    // program may crash when closed. This is probably a bug in wgpu.
    window: Arc<dyn Window>,
}
impl WinitData {
    fn new(
        window: Arc<dyn Window>,
        device: wgpu::Device,
        queue: wgpu::Queue,
        instance: &wgpu::Instance,
        adapter: &wgpu::Adapter,
    ) -> Self {
        let physical_size = window.surface_size();

        Self {
            wgpu_data: WgpuData::new(
                instance
                    .create_surface(window.clone())
                    .expect("Create surface"),
                DisplayContainerSize::new(physical_size.width, physical_size.height),
                device,
                queue,
                adapter,
            ),
            window,
        }
    }
}

/// What the display draws with, shared with whoever runs it (eg to upload wl buffers)
#[derive(Clone)]
pub struct Gpu {
    pub device: wgpu::Device,
    pub queue: wgpu::Queue,
    pub instance: wgpu::Instance,
    pub adapter: wgpu::Adapter,
}

/// Sends a request to the display, waking it. Does nothing once the display closed.
pub type DisplayProxy = Box<dyn Fn(DisplayRequest) + Send>;

/// Sent to the display by whoever runs it, through the proxy from `run_display`
#[derive(Debug, Clone)]
pub enum DisplayRequest {
    /// Where monitors go (the `displays` setting, #158)
    SetLayout(Vec<(String, layout::Placement)>),
    /// Darkens the monitor with this connector to `level` (0 to 1) when drawing, for brightness without a
    /// backlight or DDC (#158)
    SoftwareBrightness {
        connector: String,
        level: f32,
    },
    /// The ui content changed
    Redraw,
    SetPointerGrab(PointerGrab),
    /// Moves the pointer to a position in the window (physical px)
    WarpPointer([f64; 2]),
    /// Draws (even if the content is unchanged) and sends back the frames showing these screens
    /// (`[x, y, width, height]`, window px) as `DisplayNotification::Captured`
    Capture(Vec<[u32; 4]>),
}
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum PointerGrab {
    #[default]
    None,
    /// Kept inside the window
    Confined,
    /// Kept in place (falls back to confined where unsupported)
    Locked,
}

/// Sent by the display to whoever runs it (not applets)
#[derive(Debug, Clone)]
pub enum DisplayNotification {
    /// After each presented frame
    Presented,
    /// On start, and when the scale factor or monitor may have changed
    Info(DisplayInfo),
    /// Text from the input method (eg for CJK).
    /// Not a `UIEvent` since it isn't `Copy`, and only wl clients use it so far.
    Ime(ImeEvent),
    /// Raw mouse movement, which still arrives while the pointer is locked.
    /// Only wl clients use it so far.
    RelativeMotion([f64; 2]),
    /// For a `DisplayRequest::Capture`: the frames drawn on its screens, less those that couldn't be copied
    Captured(Vec<CapturedFrame>),
    /// The monitors' areas in the window, the main one first.
    /// Not sent when the window is one screen (eg in a window).
    Screens(Vec<ScreenArea>),
    /// Every connected monitor, also those off, before each `Screens` (wlr-output-management, wl output names)
    Monitors(Vec<layout::MonitorInfo>),
}
/// A screen's area in the window
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScreenArea {
    /// Its monitor's (`layout::names`), else eg `window-0`
    pub name: String,
    /// `[x, y, width, height]`, px
    pub rect: [u32; 4],
}
/// A drawn frame, copied out of the display
#[derive(Debug, Clone)]
pub struct CapturedFrame {
    /// Its top left in the window, px
    pub origin: [u32; 2],
    pub width: u32,
    pub height: u32,
    /// Rows of B,G,R,A bytes with no padding (ie little-endian `wl_shm` Argb8888)
    pub bgra: Vec<u8>,
}
#[derive(Debug, Clone)]
pub enum ImeEvent {
    /// Text being composed; `cursor` is a byte range in `text`, `None` hides it
    Preedit {
        text: String,
        cursor: Option<(usize, usize)>,
    },
    Commit(String),
}
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct DisplayInfo {
    pub scale_factor: f64,
    /// `None` if the monitor's refresh rate is unknown
    pub refresh_millihertz: Option<u32>,
}

/// REVIEW: rename this
/// REVIEW: don't even expose this to pub?
/// I'm thinking I have the UISharedData standardized, and then it has a run function that depends on each backend
pub struct UIDisplay {
    is_running: Arc<AtomicBool>,
    /// Sends to it and `display_notification_queue` may fail: the runner may be gone while shutting down
    event_queue: Sender<UIEvent>,
    display_notification_queue: Sender<DisplayNotification>,
    /// Last sent, so it is only sent when changed
    display_info: Option<DisplayInfo>,
    ui_content: TrackedEncapsulatedLock<PrimitiveScene>,
    /// From the proxy, which wakes the event loop to read them
    requests: std::sync::mpsc::Receiver<DisplayRequest>,

    key_modifiers: KeyModifiers,
    /// Last known cursor position, since winit's button and scroll events don't carry one
    cursor_position: [f64; 2],
    /// From the last drawn scene
    drawn_cursors: CursorAreas,
    /// What the window's cursor is set to; `None` is the default cursor
    applied_cursor: Option<Cursor>,
    /// The next draw is sent back (`DisplayRequest::Capture`)
    capture: bool,
    /// The content last taken wasn't drawn (its frame was skipped), so the next redraw draws it
    undrawn: bool,

    device: wgpu::Device,
    queue: wgpu::Queue,
    instance: wgpu::Instance,
    adapter: wgpu::Adapter,

    winit_data: Option<WinitData>,
}
impl UIDisplay {
    /// Returns when display is closed.
    ///
    /// Sends back a proxy through `proxy_tx` to send `DisplayRequest`s with.
    pub fn run_display(
        is_running: Arc<AtomicBool>,
        event_queue: Sender<UIEvent>,
        ui_content: TrackedEncapsulatedLock<PrimitiveScene>,
        gpu: Gpu,
        proxy_tx: &std::sync::mpsc::Sender<DisplayProxy>,
        display_notification_queue: Sender<DisplayNotification>,
    ) {
        let event_loop = smithay::reexports::winit::event_loop::EventLoop::builder()
            .with_wayland()
            .with_any_thread(true)
            .build()
            .unwrap();
        let proxy: EventLoopProxy = event_loop.create_proxy();
        let (request_tx, requests) = std::sync::mpsc::channel();
        proxy_tx
            .send(Box::new(move |request| {
                // errs only if the display already closed
                if request_tx.send(request).is_ok() {
                    proxy.wake_up();
                }
            }))
            .unwrap();
        let Gpu {
            device,
            queue,
            instance,
            adapter,
        } = gpu;
        let app = Self {
            is_running,
            event_queue,
            display_notification_queue,
            display_info: None,
            ui_content,
            requests,
            key_modifiers: KeyModifiers::NONE,
            cursor_position: [0.0, 0.0],
            drawn_cursors: CursorAreas::default(),
            applied_cursor: None,
            capture: false,
            undrawn: false,
            winit_data: None,
            device,
            queue,
            instance,
            adapter,
        };
        event_loop.run_app(app).unwrap();

        println!("Graciously ending display loop.");
    }
}
impl Drop for UIDisplay {
    fn drop(&mut self) {
        self.is_running
            .store(false, std::sync::atomic::Ordering::Relaxed);
    }
}
