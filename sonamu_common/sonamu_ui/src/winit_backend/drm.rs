//! Runs the display on a monitor directly (from a TTY, as the actual compositor), with libinput for input.
//!
//! Draws with the same wgpu renderer as the window, into each monitor's scanout buffers (GBM, imported into wgpu
//! through Vulkan, `crate::dmabuf`), which smithay's DRM backend flips onto the monitor (KMS), like niri does.

use crate::{
    display_units::{DisplayAreaPx, DisplayContainerSize, ToPx},
    dmabuf,
    touchpad_tap::{self, TapFilter},
    ui_element::{Cursor, CursorIcon, PrimitiveScene, RoundRect, SceneElement, UIPrimitiveElement},
    ui_event::{
        KeyModifiers, KeySymbol, MouseEvent, MouseEventKind, PinchPhase, SwipePhase, UIEvent,
    },
    winit_backend::{
        CapturedFrame, DisplayInfo, DisplayNotification, DisplayProxy, DisplayRequest, Gpu,
        PointerGrab, ScreenArea, UIDisplay, WgpuData,
        layout::{self, Monitor, MonitorInfo, Placement},
        rendering::{self, Region},
    },
};
use calloop::{
    EventLoop, LoopHandle, LoopSignal, RegistrationToken,
    channel::Sender,
    timer::{TimeoutAction, Timer},
};
use smithay::{
    backend::{
        allocator::{
            Format, Fourcc,
            dmabuf::Dmabuf,
            gbm::{GbmAllocator, GbmBufferFlags, GbmDevice},
        },
        drm::{DrmDevice, DrmDeviceFd, DrmEvent, DrmNode, GbmBufferedSurface},
        input::{
            AbsolutePositionEvent, Axis, AxisSource, ButtonState, Event as _,
            GestureBeginEvent as _, GestureEndEvent as _, GesturePinchUpdateEvent as _,
            GestureSwipeUpdateEvent as _, InputEvent, KeyState, KeyboardKeyEvent, PointerAxisEvent,
            PointerButtonEvent, PointerMotionEvent,
        },
        libinput::{LibinputInputBackend, LibinputSessionInterface},
        session::{Event as SessionEvent, Session, libseat::LibSeatSession},
        udev::{UdevBackend, UdevEvent, all_gpus, primary_gpu},
    },
    input::keyboard::{Keycode, Keysym, xkb},
    reexports::{
        drm::control::{Device as _, Mode, ModeTypeFlags, connector, crtc},
        input::{self as libinput, DeviceCapability, Libinput, LibinputInterface},
        rustix::{
            fs::OFlags,
            io::dup,
            ioctl::{Getter, ioctl, opcode},
        },
    },
    utils::{DeviceFd, Rectangle},
};
use sonamu_sync::TrackedEncapsulatedLock;
use std::{
    cell::RefCell,
    collections::{HashMap, VecDeque},
    os::fd::{AsRawFd as _, OwnedFd, RawFd},
    path::Path,
    rc::Rc,
    sync::{Arc, LazyLock, atomic::AtomicBool},
    time::Duration,
};
use wgpu::hal::api::Vulkan;

/// Key repeat, also given to wl clients (which repeat keys themselves)
pub const REPEAT_DELAY: Duration = Duration::from_millis(600);
pub const REPEAT_INTERVAL: Duration = Duration::from_millis(40);
/// px per wheel notch, like the winit backend
const SCROLL_PER_NOTCH: f64 = 15.0;
/// Reversed ("natural") scrolling on touchpads: content follows the fingers
const NATURAL_SCROLL: bool = true;
/// Size of the fallback box, when the cursor theme has no image
const CURSOR_SIZE: [u32; 2] = [12, 18];

/// Input devices libinput opened, by sysname (eg `event5`): the fd libinput got and a copy of it, to ask the kernel
/// which buttons are down (an ioctl, so it doesn't take libinput's events)
type DeviceFds = Rc<RefCell<HashMap<String, (RawFd, OwnedFd)>>>;

/// Opens devices for libinput through the session, keeping [`DeviceFds`]
struct RecordingInterface {
    session: LibinputSessionInterface<LibSeatSession>,
    fds: DeviceFds,
}

impl RecordingInterface {
    fn new(session: &LibSeatSession, fds: &DeviceFds) -> Self {
        Self {
            session: LibinputSessionInterface::from(session.clone()),
            fds: fds.clone(),
        }
    }
}

impl LibinputInterface for RecordingInterface {
    fn open_restricted(&mut self, path: &Path, flags: i32) -> Result<OwnedFd, i32> {
        let fd = self.session.open_restricted(path, flags)?;
        if let (Some(name), Ok(copy)) = (path.file_name(), dup(&fd)) {
            self.fds
                .borrow_mut()
                .insert(name.to_string_lossy().into_owned(), (fd.as_raw_fd(), copy));
        }
        Ok(fd)
    }

    fn close_restricted(&mut self, fd: OwnedFd) {
        self.fds
            .borrow_mut()
            .retain(|_, &mut (raw, _)| raw != fd.as_raw_fd());
        self.session.close_restricted(fd);
    }
}

/// Whether a physical mouse button (left, right or middle) of the device is down now
fn physical_button_down(fds: &DeviceFds, device: &libinput::Device) -> bool {
    /// `EVIOCGKEY`: a bit per key code, up to `KEY_MAX` (0x2ff)
    const EVIOCGKEY: u32 = opcode::read::<[u8; 0x60]>(b'E', 0x18);
    /// `BTN_LEFT`, `BTN_RIGHT`, `BTN_MIDDLE`
    const BUTTONS: [usize; 3] = [0x110, 0x111, 0x112];
    let fds = fds.borrow();
    let Some((_, fd)) = fds.get(device.sysname()) else {
        // can't tell: as if pressed, so the button event is passed on
        return true;
    };
    // SAFETY: EVIOCGKEY writes this many bytes of key bits
    let Ok(keys) = (unsafe { ioctl(fd, Getter::<EVIOCGKEY, [u8; 0x60]>::new()) }) else {
        return true;
    };
    BUTTONS
        .iter()
        .any(|&code| keys[code / 8] & (1 << (code % 8)) != 0)
}

/// A cursor uploaded to the GPU
struct CursorImage {
    texture: wgpu::TextureView,
    /// In screen px
    size: [u32; 2],
    /// In screen px
    hotspot: [u32; 2],
}

/// A connected monitor, shown or not
struct Connected {
    info: connector::Info,
    mode: Mode,
    monitor: Monitor,
}

/// A monitor, showing its part of the scene
struct DrmOutput {
    connector: connector::Handle,
    monitor: Monitor,
    mode: Mode,
    crtc: crtc::Handle,
    /// Its scanout buffers
    surface: GbmBufferedSurface<GbmAllocator<DrmDeviceFd>, ()>,
    /// The scanout buffers, as drawn into
    textures: Vec<(Dmabuf, wgpu::Texture)>,
    /// Its top left in the scene
    origin: [u32; 2],
    /// Has changed since it was last drawn
    dirty: bool,
    /// A frame is queued, until its vblank: it is drawn again after that
    pending: bool,
    /// Drew (or tried to) since the undrawn images were last forgotten
    drew: bool,
    /// For partial redraws (`partial`)
    history: History,
}

/// What a monitor showed last (`None`: unknown, so all is drawn), and its last frames' damage, newest first
#[derive(Default)]
struct History {
    drawn: Option<Vec<SceneElement>>,
    damages: VecDeque<Region>,
}
impl History {
    /// What to draw into a buffer `age` frames old (0: unknown) to show `elements` (`rendering::shown_elements`
    /// on `shown`): what changed since that frame, or `None` for all of it. Records this frame's damage.
    fn next(
        &mut self,
        elements: Vec<SceneElement>,
        shown: DisplayAreaPx,
        age: u8,
    ) -> Option<Region> {
        let frame = self.drawn.as_ref().map_or_else(
            || Region::from(shown),
            |drawn| rendering::damage(drawn, &elements, shown),
        );
        self.drawn = Some(elements);
        self.damages.push_front(frame);
        self.damages.truncate(MAX_AGE);
        let age = usize::from(age);
        (age > 0 && age <= self.damages.len())
            .then(|| {
                self.damages
                    .iter()
                    .take(age)
                    .fold(Region::default(), Region::union)
            })
            // all of it: drawn whole (cleared by the pass)
            .filter(|damage| !damage.covers(shown))
    }

    /// Forgets what was shown, so the next frame is drawn whole
    fn forget(&mut self) {
        *self = Self::default();
    }
}
impl DrmOutput {
    /// The scene px it shows
    fn shown(&self) -> DisplayAreaPx {
        rendering::shown_area(self.origin.map(|coord| coord as f32), self.monitor.size)
    }

    /// It shows part of one of `screens` (`[x, y, width, height]`, scene px)
    fn shows_any(&self, screens: &[[u32; 4]]) -> bool {
        let [left, top] = self.origin;
        let [width, height] = self.monitor.size;
        screens.iter().any(|&[x, y, w, h]| {
            x < left + width && left < x + w && y < top + height && top < y + h
        })
    }

    /// Draws the scene into its next buffer and queues it to be shown
    fn draw(
        &mut self,
        renderer: &mut WgpuData,
        scene: &mut PrimitiveScene,
        capture: bool,
    ) -> Result<Option<CapturedFrame>, String> {
        self.drew = true;
        let (buffer, age) = self.surface.next_buffer().map_err(|err| err.to_string())?;
        let shown = self.shown();
        let limit = partial()
            .then(|| {
                let elements = rendering::shown_elements(scene, shown);
                self.history.next(elements, shown, age)
            })
            .flatten();
        let scene_len = scene.elements.len();
        for area in limit
            .iter()
            .flat_map(Region::areas)
            .filter(|_| debug_damage())
        {
            let outline = (
                UIPrimitiveElement::RoundRect(RoundRect {
                    corner_radius: 0.0,
                    border_width: 2.0,
                    main_color: [0.0; 4],
                    border_color: [1.0, 0.0, 0.0, 1.0],
                }),
                area.intersection(shown),
                None,
            );
            // drawn, so where it was is redrawn once it's gone
            if let Some(drawn) = &mut self.history.drawn {
                drawn.push(outline.clone());
            }
            scene.elements.push(outline);
        }
        let texture =
            if let Some((_, texture)) = self.textures.iter().find(|(drawn, _)| *drawn == buffer) {
                texture.clone()
            } else {
                let texture = dmabuf::import(&renderer.device, &buffer, SCANOUT_USAGE)
                    .ok_or("can't import a scanout buffer into wgpu")?;
                self.textures.push((buffer, texture.clone()));
                texture
            };
        let captured = UIDisplay::draw_to(
            renderer,
            &texture,
            scene,
            capture,
            self.origin,
            limit.as_ref(),
        );
        scene.elements.truncate(scene_len);
        if limit.is_some() {
            // its images outside the damage still show
            renderer.keep_shown(scene, shown);
            crate::profile::add("partial", 1.0);
        }
        // no fences yet, so it has to be drawn before it's flipped
        let wait = crate::profile::start();
        let _ = renderer.device.poll(wgpu::PollType::wait_indefinitely());
        renderer.profile.add_since("gpu wait", wait);
        renderer.profile.frame_done();
        // what changed on the monitor since its last frame, for the kernel (eg a panel refreshing only that)
        let damage = self
            .history
            .damages
            .front()
            .filter(|_| partial())
            .map(|damage| {
                let [x, y] = self.origin.map(u32::cast_signed);
                damage
                    .areas()
                    .iter()
                    .map(|area| {
                        let [[left, top], _] = area.0;
                        let size = area.size();
                        Rectangle::new(
                            (left - x, top - y).into(),
                            (size.width.cast_signed(), size.height.cast_signed()).into(),
                        )
                    })
                    .collect()
            });
        self.surface
            .queue_buffer(None, damage, ())
            .map_err(|err| err.to_string())?;
        self.dirty = false;
        self.pending = true;
        Ok(captured)
    }
}

/// Oldest buffer redrawn in part; older (or new) ones are drawn whole. Swapchains have 2-4.
const MAX_AGE: usize = 4;

/// Monitors redraw only what changed since their buffer's frame (buffer age; #120), unless `SONAMU_DAMAGE=0`;
/// `SONAMU_DEBUG_DAMAGE=1` also outlines what each frame redrew
fn partial() -> bool {
    static PARTIAL: LazyLock<bool> = LazyLock::new(|| {
        std::env::var_os("SONAMU_DAMAGE").is_none_or(|value| value != "0") || debug_damage()
    });
    *PARTIAL
}

fn debug_damage() -> bool {
    static DEBUG: LazyLock<bool> =
        LazyLock::new(|| std::env::var_os("SONAMU_DEBUG_DAMAGE").is_some_and(|value| value == "1"));
    *DEBUG
}

/// Scanout buffers are drawn into, and copied out for captures
const SCANOUT_USAGE: wgpu::TextureUsages =
    wgpu::TextureUsages::RENDER_ATTACHMENT.union(wgpu::TextureUsages::COPY_SRC);

struct DrmDisplay {
    is_running: Arc<AtomicBool>,
    event_queue: Sender<UIEvent>,
    display_notification_queue: Sender<DisplayNotification>,
    ui_content: TrackedEncapsulatedLock<PrimitiveScene>,
    loop_signal: LoopSignal,
    loop_handle: LoopHandle<'static, Self>,

    /// Before the devices, since the surfaces must be dropped first.
    /// The main one first, then in connector order (`layout::arrange`).
    outputs: Vec<DrmOutput>,
    /// Every connected monitor, also those off
    connected: Vec<Connected>,
    /// Where they go (`DisplayRequest::SetLayout`)
    layout: Vec<(String, Placement)>,
    /// Brightness drawn darker, by connector (`DisplayRequest::SoftwareBrightness`)
    software_brightness: HashMap<String, f32>,
    /// Draws into every output's buffers
    renderer: WgpuData,
    /// The last scene, redrawn when only the pointer moves
    scene: PrimitiveScene,
    needs_draw: bool,
    /// New content not drawn yet: clients are told it was presented once it is, so they draw at the monitors' rate
    unpresented: bool,
    /// Screens to capture (`DisplayRequest::Capture`), until every monitor showing one drew once
    capture: Vec<[u32; 4]>,
    /// The monitors drawn for `capture`, with their frames (`None`: couldn't be copied)
    captured: Vec<(crtc::Handle, Option<CapturedFrame>)>,
    /// Every output's area
    size: DisplayContainerSize,

    pointer: [f64; 2],
    pointer_grab: PointerGrab,
    cursor_theme: xcursor::CursorTheme,
    /// The last drawn cursor, `None` if it had no image
    cursor_image: Option<(Cursor, Option<CursorImage>)>,
    /// The cursor element last drawn over the scene (`None`: hidden): monitors it leaves or enters are drawn again
    cursor_drawn: Option<SceneElement>,
    /// Sends `Presented` a refresh later, while new content changed no monitor (so no frame is queued to pace clients)
    present_timer: Option<RegistrationToken>,
    keyboard: xkb::State,
    /// The key being repeated (xkb keycode) and its timer
    repeat: Option<(Keycode, RegistrationToken)>,
    /// The fingers of the swipe going on
    swipe: Option<u32>,

    drm_device: DrmDevice,
    gbm: GbmDevice<DrmDeviceFd>,
    /// What the renderer can draw into
    formats: Vec<Format>,
    session: LibSeatSession,
    libinput: Libinput,
    device_fds: DeviceFds,
    tap_filter: TapFilter,
}

/// Like `UIDisplay::run_display`, but on the monitor directly. Returns when the display is closed.
///
/// Needs a session (logind or seatd), GBM, and wgpu on Vulkan with dmabuf import (`crate::dmabuf`).
/// If any is missing, it logs why and returns, which ends the runner.
#[expect(
    clippy::needless_pass_by_value,
    reason = "same arguments as `UIDisplay::run_display`"
)]
pub fn run_drm_display(
    is_running: Arc<AtomicBool>,
    event_queue: Sender<UIEvent>,
    ui_content: TrackedEncapsulatedLock<PrimitiveScene>,
    gpu: Gpu,
    proxy_tx: &std::sync::mpsc::Sender<DisplayProxy>,
    display_notification_queue: Sender<DisplayNotification>,
) {
    let mut event_loop: EventLoop<DrmDisplay> = EventLoop::try_new().unwrap();
    let (request_tx, request_rx) = calloop::channel::channel();
    // first, so whoever runs this isn't left waiting if setting up fails
    proxy_tx
        .send(Box::new(move |request| {
            // errs only if the display already closed
            let _ = request_tx.send(request);
        }))
        .unwrap();

    let mut display = match DrmDisplay::new(
        is_running,
        event_queue,
        display_notification_queue,
        ui_content,
        &gpu,
        &event_loop,
    ) {
        Ok(display) => display,
        Err(err) => {
            log::error!("Can't run on the monitor directly: {err}");
            return;
        }
    };

    event_loop
        .handle()
        .insert_source(request_rx, |event, &mut (), display| match event {
            calloop::channel::Event::Msg(request) => display.handle_request(request),
            calloop::channel::Event::Closed => display.loop_signal.stop(),
        })
        .unwrap();

    event_loop
        .run(None, &mut display, |display| {
            if !display
                .is_running
                .load(std::sync::atomic::Ordering::Relaxed)
            {
                display.loop_signal.stop();
                return;
            }
            // once per batch, so pointer motion doesn't draw once per event
            if std::mem::take(&mut display.needs_draw) {
                display.draw();
            }
        })
        .unwrap();
    println!("Graciously ending display loop.");
}

impl DrmDisplay {
    fn new(
        is_running: Arc<AtomicBool>,
        event_queue: Sender<UIEvent>,
        display_notification_queue: Sender<DisplayNotification>,
        ui_content: TrackedEncapsulatedLock<PrimitiveScene>,
        gpu: &Gpu,
        event_loop: &EventLoop<'static, Self>,
    ) -> Result<Self, String> {
        let (mut session, notifier) =
            LibSeatSession::new().map_err(|err| format!("no session (logind or seatd): {err}"))?;
        let seat = session.seat();
        let drm = open_gpu(&mut session, &seat)?;
        // starting from every monitor off
        let (drm_device, drm_notifier) =
            DrmDevice::new(drm.clone(), true).map_err(|err| format!("can't use DRM: {err}"))?;
        let gbm = GbmDevice::new(drm).map_err(|err| format!("can't use GBM: {err}"))?;
        let formats = scanout_formats(gpu)?;
        let keymap = default_keymap()?;

        let device_fds = DeviceFds::default();
        let mut libinput = Libinput::new_with_udev(RecordingInterface::new(&session, &device_fds));
        libinput
            .udev_assign_seat(&seat)
            .map_err(|()| "can't assign libinput to the seat")?;

        let handle = event_loop.handle();
        handle
            .insert_source(
                LibinputInputBackend::new(libinput.clone()),
                |event, &mut (), display: &mut Self| display.handle_input(event),
            )
            .map_err(|err| err.to_string())?;
        handle
            .insert_source(notifier, |event, &mut (), display: &mut Self| {
                display.handle_session(event);
            })
            .map_err(|err| err.to_string())?;
        handle
            .insert_source(drm_notifier, |event, _, display: &mut Self| match event {
                DrmEvent::VBlank(crtc) => display.vblank(crtc),
                DrmEvent::Error(err) => log::error!("DRM error: {err}"),
            })
            .map_err(|err| err.to_string())?;
        // monitors plugged in or out
        handle
            .insert_source(
                UdevBackend::new(&seat).map_err(|err| format!("can't watch udev: {err}"))?,
                |event, _, display: &mut Self| {
                    if let UdevEvent::Changed { .. } | UdevEvent::Added { .. } = event {
                        display.update_outputs();
                    }
                },
            )
            .map_err(|err| err.to_string())?;

        let mut display = Self {
            is_running,
            event_queue,
            display_notification_queue,
            ui_content,
            loop_signal: event_loop.get_signal(),
            loop_handle: handle,
            outputs: Vec::new(),
            connected: Vec::new(),
            layout: Vec::new(),
            software_brightness: HashMap::new(),
            renderer: WgpuData::offscreen(
                dmabuf::WGPU_FORMAT,
                gpu.device.clone(),
                gpu.queue.clone(),
            ),
            scene: PrimitiveScene::new_empty(),
            needs_draw: true,
            unpresented: false,
            capture: Vec::new(),
            captured: Vec::new(),
            size: DisplayContainerSize::new(0, 0),
            pointer: [0.0, 0.0],
            pointer_grab: PointerGrab::None,
            cursor_theme: xcursor::CursorTheme::load(
                &std::env::var("XCURSOR_THEME").unwrap_or_else(|_| "default".to_string()),
            ),
            cursor_image: None,
            cursor_drawn: None,
            present_timer: None,
            keyboard: xkb::State::new(&keymap),
            repeat: None,
            swipe: None,
            drm_device,
            gbm,
            formats,
            session,
            libinput,
            device_fds,
            tap_filter: TapFilter::default(),
        };
        display.update_outputs();
        let Some(first) = display.outputs.first() else {
            return Err("can't show on any monitor".to_string());
        };
        display.pointer = [
            f64::from(display.size.width) / 2.0,
            f64::from(display.size.height) / 2.0,
        ];
        display
            .display_notification_queue
            .send(DisplayNotification::Info(DisplayInfo {
                scale_factor: 1.0,
                // the first monitor's, for the clients
                refresh_millihertz: Some(refresh_millihertz(&first.mode)),
            }))
            .unwrap();
        Ok(display)
    }

    fn handle_session(&mut self, event: SessionEvent) {
        match event {
            SessionEvent::PauseSession => {
                self.libinput.suspend();
                self.stop_repeat();
                self.drm_device.pause();
            }
            SessionEvent::ActivateSession => {
                if self.libinput.resume().is_err() {
                    log::error!("Couldn't resume libinput");
                }
                // the monitors showed something else meanwhile, so from a known state
                if let Err(err) = self.drm_device.activate(true) {
                    log::error!("Couldn't take the monitors back: {err}");
                }
                for output in &mut self.outputs {
                    if let Err(err) = output.surface.surface().reset_state() {
                        log::warn!("Couldn't reset {:?}: {err}", output.connector);
                    }
                    output.surface.reset_buffers();
                    output.textures.clear();
                    output.history.forget();
                    // its vblank won't come
                    output.pending = false;
                    output.dirty = true;
                }
                // monitors may have been plugged in meanwhile
                self.update_outputs();
                self.needs_draw = true;
            }
        }
    }

    /// Shows on the connected monitors (at startup, and when they may have changed, eg one was plugged in):
    /// keeps the ones still connected at the same mode, adds the others, and arranges them.
    fn update_outputs(&mut self) {
        let connected = connected_outputs(&self.drm_device).unwrap_or_else(|err| {
            log::warn!("Can't list the monitors: {err}");
            Vec::new()
        });
        self.connected = connected
            .into_iter()
            .map(|(info, mode)| {
                let (width, height) = mode.size();
                let monitor = Monitor {
                    connector: format!("{}-{}", info.interface().as_str(), info.interface_id()),
                    identity: layout::identity(
                        &edid(&self.drm_device, info.handle()).unwrap_or_default(),
                    ),
                    size: [u32::from(width), u32::from(height)],
                };
                Connected {
                    info,
                    mode,
                    monitor,
                }
            })
            .collect();
        self.arrange();
    }

    /// Shows the monitors that aren't off, placed by `layout`, the main one first, and tells the runner
    fn arrange(&mut self) {
        let monitors: Vec<Monitor> = self
            .connected
            .iter()
            .map(|connected| connected.monitor.clone())
            .collect();
        let names = layout::names(&monitors);
        let arranged = layout::arrange(&monitors, &self.layout);
        let mut old = std::mem::take(&mut self.outputs);
        // gone and off ones first, so a monitor with a new mode gets a new surface (and its CRTC is free)
        old.retain(|output| {
            arranged.iter().any(|&(index, _)| {
                let connected = &self.connected[index];
                (connected.info.handle(), connected.mode) == (output.connector, output.mode)
            })
        });
        let mut size = DisplayContainerSize::new(0, 0);
        let mut screens = Vec::new();
        let mut positions = vec![None; monitors.len()];
        for (index, origin @ [x, y]) in arranged {
            let Connected { info, mode, .. } = &self.connected[index];
            let mut output = if let Some(old_index) = old
                .iter()
                .position(|output| output.connector == info.handle())
            {
                old.swap_remove(old_index)
            } else {
                let used = old
                    .iter()
                    .chain(&self.outputs)
                    .map(|output| output.crtc)
                    .collect::<Vec<_>>();
                let (info, mode, monitor) = (info.clone(), *mode, monitors[index].clone());
                match self.new_output(&info, mode, monitor, &used) {
                    Ok(output) => output,
                    Err(err) => {
                        log::error!("Can't show on {:?}: {err}", info.handle());
                        continue;
                    }
                }
            };
            let [width, height] = output.monitor.size;
            if output.origin != origin {
                output.history.forget();
            }
            output.origin = origin;
            output.dirty = true;
            positions[index] = Some(origin);
            screens.push(ScreenArea {
                name: names[index].clone(),
                rect: [x, y, width, height],
            });
            size =
                DisplayContainerSize::new(size.width.max(x + width), size.height.max(y + height));
            self.outputs.push(output);
        }
        if self.outputs.is_empty() {
            return;
        }
        if size != self.size {
            self.size = size;
            self.pointer = self.clamp_to_screen(self.pointer);
            self.send(UIEvent::WindowResized(size));
        }
        let main = self.outputs[0].connector;
        let monitors = self
            .connected
            .iter()
            .zip(monitors)
            .zip(names)
            .zip(positions)
            .map(|(((connected, monitor), name), position)| MonitorInfo {
                monitor,
                name,
                physical_size: connected.info.size().map_or([0; 2], |(w, h)| [w, h]),
                refresh_millihertz: refresh_millihertz(&connected.mode),
                position,
                primary: connected.info.handle() == main,
            })
            .collect();
        // first, so the runner names the screens' wl outputs after their connectors
        let _ = self
            .display_notification_queue
            .send(DisplayNotification::Monitors(monitors));
        let _ = self
            .display_notification_queue
            .send(DisplayNotification::Screens(screens));
        self.needs_draw = true;
    }

    /// Scanout buffers on the monitor, on a CRTC that isn't `used`
    fn new_output(
        &mut self,
        info: &connector::Info,
        mode: Mode,
        monitor: Monitor,
        used: &[crtc::Handle],
    ) -> Result<DrmOutput, String> {
        let connector = info.handle();
        let (width, height) = mode.size();
        // its names for the `displays` setting
        log::info!(
            "Showing on {} \"{}\" at {width}x{height}@{}mHz",
            monitor.connector,
            monitor.description(),
            refresh_millihertz(&mode)
        );
        let resources = self
            .drm_device
            .resource_handles()
            .map_err(|err| err.to_string())?;
        let crtc = info
            .encoders()
            .iter()
            .filter_map(|&encoder| self.drm_device.get_encoder(encoder).ok())
            .flat_map(|encoder| resources.filter_crtcs(encoder.possible_crtcs()))
            .find(|crtc| !used.contains(crtc))
            .ok_or("no free CRTC")?;
        let surface = self
            .drm_device
            .create_surface(crtc, mode, &[connector])
            .map_err(|err| err.to_string())?;
        let surface = GbmBufferedSurface::new(
            surface,
            GbmAllocator::new(
                self.gbm.clone(),
                GbmBufferFlags::RENDERING | GbmBufferFlags::SCANOUT,
            ),
            &[Fourcc::Xrgb8888, Fourcc::Argb8888],
            self.formats.iter().copied(),
        )
        .map_err(|err| err.to_string())?;
        Ok(DrmOutput {
            connector,
            monitor,
            mode,
            crtc,
            surface,
            textures: Vec::new(),
            origin: [0, 0],
            dirty: true,
            pending: false,
            drew: false,
            history: History::default(),
        })
    }

    fn handle_request(&mut self, request: DisplayRequest) {
        match request {
            DisplayRequest::SetLayout(layout) => {
                if layout != self.layout {
                    self.layout = layout;
                    self.arrange();
                }
            }
            DisplayRequest::SoftwareBrightness { connector, level } => {
                for output in &mut self.outputs {
                    output.dirty |= output.monitor.connector == connector;
                }
                self.software_brightness.insert(connector, level);
                self.needs_draw = true;
            }
            DisplayRequest::Redraw => self.needs_draw = true,
            DisplayRequest::Capture(screens) => {
                for screen in screens {
                    if !self.capture.contains(&screen) {
                        self.capture.push(screen);
                    }
                }
                // drawn again even if unchanged, to be copied out
                for output in &mut self.outputs {
                    output.dirty |= output.shows_any(&self.capture);
                }
                self.needs_draw = true;
            }
            // the pointer never leaves the monitor anyway; a lock just stops moving it
            DisplayRequest::SetPointerGrab(grab) => self.pointer_grab = grab,
            DisplayRequest::WarpPointer(position) => {
                self.pointer = self.clamp_to_screen(position);
                self.needs_draw = true;
            }
        }
    }

    /// Takes the new content, and draws it on the monitors where it changed (after its vblank, if one is
    /// showing the last frame)
    fn draw(&mut self) {
        if let Some(scene) = self.ui_content.get_if_dirty() {
            let old = std::mem::replace(&mut self.scene, scene);
            self.unpresented = true;
            // now, even if no monitor draws it: it may fill a texture shown nowhere yet, holding the client's buffer
            rendering::do_pending(&self.renderer.device, &self.renderer.queue, &self.scene);
            // forget the images not drawn since the last time, once every monitor drew: one that waited
            // for its vblank meanwhile hasn't drawn its own, which would be uploaded again
            if self.outputs.iter().all(|output| output.drew) {
                self.renderer.forget_undrawn();
                for output in &mut self.outputs {
                    output.drew = false;
                }
            }
            // one not dirty shows `old` (and the cursor drawn), which looks the same there
            for output in &mut self.outputs {
                let shown = output.shown();
                if !output.dirty && rendering::changed_on(&old, &self.scene, shown) {
                    output.dirty = true;
                } else if !output.dirty {
                    self.renderer.keep_shown(&self.scene, shown);
                    output.drew = true;
                }
            }
        }
        self.draw_outputs();
    }

    /// Draws the changed monitors that aren't waiting for a vblank
    fn draw_outputs(&mut self) {
        let cursor = self.cursor_element();
        if cursor != self.cursor_drawn {
            for output in &mut self.outputs {
                let shown = output.shown();
                output.dirty |= [&cursor, &self.cursor_drawn]
                    .into_iter()
                    .flatten()
                    .any(|(_, area, clip)| rendering::visible_area(*area, *clip, shown).is_some());
            }
            self.cursor_drawn.clone_from(&cursor);
        }
        // on another VT; everything is drawn again when back
        if !self.drm_device.is_active() {
            return;
        }
        if !self.outputs.iter().any(|output| output.dirty) {
            // no frame will be shown for the new content, so clients are paced by a timer instead
            if self.unpresented && self.present_timer.is_none() {
                self.present_later();
            }
            return;
        }
        if !self
            .outputs
            .iter()
            .any(|output| output.dirty && !output.pending)
        {
            return;
        }
        // drawn over the scene for this draw only (cloning the scene each draw was costly)
        let scene_len = self.scene.elements.len();
        if let Some(cursor) = cursor {
            self.scene.elements.push(cursor);
        }
        // software brightness: black over the monitor, cursor and all
        for output in &self.outputs {
            let level = self
                .software_brightness
                .get(&output.monitor.connector)
                .copied()
                .unwrap_or(1.0);
            if level < 1.0 {
                let [x, y] = output.origin.map(u32::cast_signed);
                let [width, height] = output.monitor.size.map(u32::cast_signed);
                self.scene.elements.push((
                    UIPrimitiveElement::RoundRect(RoundRect {
                        corner_radius: 0.0,
                        border_width: 0.0,
                        main_color: [0.0, 0.0, 0.0, 1.0 - level.clamp(0.0, 1.0)],
                        border_color: [0.0; 4],
                    }),
                    DisplayAreaPx::new(x, y, x + width, y + height),
                    None,
                ));
            }
        }
        for output in &mut self.outputs {
            if !output.dirty || output.pending {
                continue;
            }
            let capture = output.shows_any(&self.capture)
                && !self.captured.iter().any(|(crtc, _)| *crtc == output.crtc);
            match output.draw(&mut self.renderer, &mut self.scene, capture) {
                Ok(frame) if capture => self.captured.push((output.crtc, frame)),
                Ok(_) => {}
                Err(err) => log::warn!("Couldn't draw on {:?}: {err}", output.connector),
            }
        }
        self.scene.elements.truncate(scene_len);
        self.send_captured();
        self.presented();
    }

    /// Tells the runner the new content shows, if not told yet
    fn presented(&mut self) {
        if let Some(token) = self.present_timer.take() {
            self.loop_handle.remove(token);
        }
        if std::mem::take(&mut self.unpresented) {
            let _ = self
                .display_notification_queue
                .send(DisplayNotification::Presented);
        }
    }

    /// `presented` after a refresh of the main monitor
    fn present_later(&mut self) {
        let refresh = self
            .outputs
            .first()
            .map_or(0, |output| refresh_millihertz(&output.mode));
        let interval = Duration::from_micros(1_000_000_000 / u64::from(refresh.max(1_000)));
        let token = self
            .loop_handle
            .insert_source(Timer::from_duration(interval), |_, &mut (), display| {
                display.present_timer = None;
                display.presented();
                TimeoutAction::Drop
            })
            .unwrap();
        self.present_timer = Some(token);
    }

    /// Sends the capture once every monitor showing its screens drew for it
    fn send_captured(&mut self) {
        let done = self.outputs.iter().all(|output| {
            !output.shows_any(&self.capture)
                || self.captured.iter().any(|(crtc, _)| *crtc == output.crtc)
        });
        if self.capture.is_empty() || !done {
            return;
        }
        self.capture.clear();
        let frames = std::mem::take(&mut self.captured)
            .into_iter()
            .filter_map(|(_, frame)| frame)
            .collect();
        let _ = self
            .display_notification_queue
            .send(DisplayNotification::Captured(frames));
    }

    /// The monitor showed its queued frame, so it can draw again
    fn vblank(&mut self, crtc: crtc::Handle) {
        let Some(output) = self.outputs.iter_mut().find(|output| output.crtc == crtc) else {
            return;
        };
        if let Err(err) = output.surface.frame_submitted() {
            log::warn!("Frame on {:?} failed: {err}", output.connector);
        }
        output.pending = false;
        self.draw_outputs();
    }

    /// The cursor to draw over the scene (a software cursor), unless hidden
    fn cursor_element(&mut self) -> Option<SceneElement> {
        let cursor = self
            .scene
            .cursors
            .cursor_at(self.pointer)
            .cloned()
            .unwrap_or(Cursor::Named(CursorIcon::Default));
        if cursor == Cursor::Hidden {
            None
        } else {
            if self
                .cursor_image
                .as_ref()
                .is_none_or(|(drawn, _)| *drawn != cursor)
            {
                let image = self.load_cursor(&cursor);
                self.cursor_image = Some((cursor, image));
            }
            let [x, y] = self.pointer.map(|value| value as i32);
            let scaled = |value: u32| (value as f32 * self.scene.cursor_scale).round() as i32;
            Some(
                match self
                    .cursor_image
                    .as_ref()
                    .and_then(|(_, image)| image.as_ref())
                {
                    Some(image) => {
                        let [w, h] = image.size.map(scaled);
                        let x = x - scaled(image.hotspot[0]);
                        let y = y - scaled(image.hotspot[1]);
                        (
                            UIPrimitiveElement::Texture(image.texture.clone().into()),
                            DisplayAreaPx::new(x, y, x.saturating_add(w), y.saturating_add(h)),
                            None,
                        )
                    }
                    // a white box with a black outline
                    None => (
                        UIPrimitiveElement::RoundRect(RoundRect {
                            corner_radius: 2.0,
                            border_width: 1.0,
                            main_color: [1.0, 1.0, 1.0, 1.0],
                            border_color: [0.0, 0.0, 0.0, 1.0],
                        }),
                        DisplayAreaPx::new(
                            x,
                            y,
                            x.saturating_add(scaled(CURSOR_SIZE[0])),
                            y.saturating_add(scaled(CURSOR_SIZE[1])),
                        ),
                        None,
                    ),
                },
            )
        }
    }

    /// Uploads the cursor's image, `None` if it has none (or is hidden)
    fn load_cursor(&self, cursor: &Cursor) -> Option<CursorImage> {
        let (rgba, size, hotspot, scale) = match cursor {
            Cursor::Hidden => return None,
            Cursor::Named(icon) => {
                let image = self.load_theme_cursor(*icon).or_else(|| {
                    log::warn!("No cursor {icon:?} in the theme");
                    self.load_theme_cursor(CursorIcon::Default)
                })?;
                (
                    image.pixels_rgba.into(),
                    [image.width, image.height],
                    [image.xhot, image.yhot],
                    1.0,
                )
            }
            Cursor::Custom {
                rgba,
                width,
                height,
                hotspot,
                scale,
            } => (
                rgba.clone(),
                [u32::from(*width), u32::from(*height)],
                hotspot.map(u32::from),
                *scale,
            ),
        };

        let WgpuData { device, queue, .. } = &self.renderer;
        // what can't be a texture (wgpu panics on one): the fallback box is drawn
        let max = device.limits().max_texture_dimension_2d;
        let bytes = 4 * u64::from(size[0]) * u64::from(size[1]);
        if size.iter().any(|&side| side == 0 || side > max) || rgba.len() as u64 != bytes {
            return None;
        }
        let scale = if scale.is_finite() && scale > 0.0 {
            scale
        } else {
            1.0
        };
        let texture = device.create_texture(&wgpu::TextureDescriptor {
            size: wgpu::Extent3d {
                width: size[0],
                height: size[1],
                depth_or_array_layers: 1,
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: wgpu::TextureFormat::Rgba8UnormSrgb,
            usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
            label: Some("cursor_texture"),
            view_formats: &[],
        });
        queue.write_texture(
            texture.as_image_copy(),
            &rgba,
            wgpu::TexelCopyBufferLayout {
                offset: 0,
                bytes_per_row: Some(4 * size[0]),
                rows_per_image: None,
            },
            texture.size(),
        );
        // image px to screen px; the texture is stretched to the drawn size
        let to_screen = |px: [u32; 2]| px.map(|px| (px as f32 / scale).round().to_px());
        Some(CursorImage {
            texture: texture.create_view(&wgpu::TextureViewDescriptor::default()),
            size: to_screen(size).map(|px| px.max(1)),
            hotspot: to_screen(hotspot),
        })
    }

    /// The icon's first frame from the theme, at the size closest to `XCURSOR_SIZE` (24 by default)
    fn load_theme_cursor(&self, icon: CursorIcon) -> Option<xcursor::parser::Image> {
        let wanted_size = std::env::var("XCURSOR_SIZE")
            .ok()
            .and_then(|size| size.parse().ok())
            .unwrap_or(24);
        let path = std::iter::once(icon.name())
            .chain(icon.alt_names().iter().copied())
            .find_map(|name| self.cursor_theme.load_icon(name))?;
        let images = xcursor::parser::parse_xcursor(&std::fs::read(path).ok()?)?;
        images
            .into_iter()
            .min_by_key(|image| image.size.abs_diff(wanted_size))
    }

    /// The closest point on a monitor (not just in their bounding box, which has gaps when their sizes differ)
    fn clamp_to_screen(&self, [x, y]: [f64; 2]) -> [f64; 2] {
        // within `length` px from `start` (also for an empty length)
        let clamp = |value: f64, start: u32, length: u32| {
            value.clamp(
                f64::from(start),
                f64::from(start) + f64::from(length.max(1) - 1),
            )
        };
        self.outputs
            .iter()
            .map(|output| {
                let ([left, top], [width, height]) = (output.origin, output.monitor.size);
                [clamp(x, left, width), clamp(y, top, height)]
            })
            .min_by(|a, b| {
                let distance = |[px, py]: [f64; 2]| (px - x).hypot(py - y);
                distance(*a).total_cmp(&distance(*b))
            })
            .unwrap_or([clamp(x, 0, self.size.width), clamp(y, 0, self.size.height)])
    }

    fn send(&self, event: UIEvent) {
        // the runner may be gone while shutting down
        let _ = self.event_queue.send(event);
    }

    /// `time_msec` is the libinput event's, since events may be handled in batches (eg after a draw)
    fn send_mouse(&self, kind: MouseEventKind, time_msec: u32) {
        self.send(UIEvent::Mouse(MouseEvent {
            position: self.pointer,
            kind,
            time_msec: Some(time_msec),
        }));
    }

    fn handle_input(&mut self, event: InputEvent<LibinputInputBackend>) {
        match event {
            InputEvent::DeviceAdded { mut device } => {
                // touchpads only (they have gestures), so mouse wheels keep the usual direction
                if device.has_capability(DeviceCapability::Gesture)
                    && device.config_scroll_has_natural_scroll()
                {
                    let _ = device.config_scroll_set_natural_scroll_enabled(NATURAL_SCROLL);
                }
                // taps always reach `tap_filter`, which applies the setting (so it needs no device reconfiguring)
                if device.config_tap_finger_count() > 0 {
                    let _ = device.config_tap_set_enabled(true);
                    let _ = device.config_tap_set_drag_enabled(true);
                }
            }
            InputEvent::Keyboard { event } => {
                self.handle_key(event.key_code(), event.state() == KeyState::Pressed);
            }
            InputEvent::PointerMotion { event } => {
                if event.device().config_tap_finger_count() > 0
                    && let Some(button) = self
                        .tap_filter
                        .moved(touchpad_tap::mode(), event.time().millis())
                {
                    // where the tap was, before this motion
                    self.send_mouse(
                        MouseEventKind::Button {
                            button,
                            pressed: true,
                        },
                        event.time().millis(),
                    );
                }
                let delta = event.delta_unaccel();
                let _ = self
                    .display_notification_queue
                    .send(DisplayNotification::RelativeMotion([delta.x, delta.y]));
                if self.pointer_grab != PointerGrab::Locked {
                    let delta = event.delta();
                    self.pointer = self
                        .clamp_to_screen([self.pointer[0] + delta.x, self.pointer[1] + delta.y]);
                    self.needs_draw = true;
                    self.send_mouse(MouseEventKind::Motion, event.time().millis());
                }
            }
            InputEvent::PointerMotionAbsolute { event } => {
                let position = event
                    .position_transformed((self.size.width as i32, self.size.height as i32).into());
                self.pointer = self.clamp_to_screen([position.x, position.y]);
                self.needs_draw = true;
                self.send_mouse(MouseEventKind::Motion, event.time().millis());
            }
            InputEvent::PointerButton { event } => {
                let button = event.button_code();
                let pressed = event.state() == ButtonState::Pressed;
                let device = event.device();
                let touchpad = device.config_tap_finger_count() > 0;
                let tap = pressed && touchpad && !physical_button_down(&self.device_fds, &device);
                let time = event.time().millis();
                // only touchpads' buttons are filtered: the filter knows a held tap by its button, so
                // another device's (eg a mouse click during a tap-and-drag) would be taken for the tap's
                if !touchpad
                    || self.tap_filter.pass(
                        touchpad_tap::mode(),
                        touchpad_tap::window_ms(),
                        tap,
                        button,
                        pressed,
                        time,
                    )
                {
                    self.send_mouse(MouseEventKind::Button { button, pressed }, time);
                }
            }
            InputEvent::PointerAxis { event } => {
                let axis_delta = |axis| {
                    // wheels give notches, touchpads give px
                    event.amount_v120(axis).map_or_else(
                        || (event.amount(axis).unwrap_or(0.0), None),
                        |v120| (v120 / 120.0 * SCROLL_PER_NOTCH, Some(v120 as i32)),
                    )
                };
                let (x, x_v120) = axis_delta(Axis::Horizontal);
                let (y, y_v120) = axis_delta(Axis::Vertical);
                // like niri: libinput ends a finger scroll with an explicit 0 on that axis
                let stop =
                    |axis| event.source() == AxisSource::Finger && event.amount(axis) == Some(0.0);
                self.send_mouse(
                    MouseEventKind::Scroll {
                        delta: [x, y],
                        v120: (x_v120.is_some() || y_v120.is_some())
                            .then(|| [x_v120.unwrap_or(0), y_v120.unwrap_or(0)]),
                        stop: [stop(Axis::Horizontal), stop(Axis::Vertical)],
                        ctrl: self.modifiers().ctrl,
                        logo: self.modifiers().logo,
                    },
                    event.time().millis(),
                );
            }
            event => self.handle_gesture(event),
        }
    }

    fn handle_gesture(&mut self, event: InputEvent<LibinputInputBackend>) {
        match event {
            InputEvent::GestureSwipeBegin { event } => {
                self.swipe = Some(event.fingers());
                self.send(UIEvent::Swipe {
                    fingers: event.fingers(),
                    phase: SwipePhase::Begin,
                });
            }
            InputEvent::GestureSwipeUpdate { event } => {
                let Some(fingers) = self.swipe else {
                    return;
                };
                let delta = event.delta();
                self.send(UIEvent::Swipe {
                    fingers,
                    phase: SwipePhase::Update([delta.x, delta.y]),
                });
            }
            InputEvent::GestureSwipeEnd { event } => {
                let Some(fingers) = self.swipe.take() else {
                    return;
                };
                self.send(UIEvent::Swipe {
                    fingers,
                    phase: SwipePhase::End {
                        cancelled: event.cancelled(),
                    },
                });
            }
            InputEvent::GesturePinchBegin { event } => {
                self.send(UIEvent::Pinch(PinchPhase::Begin {
                    fingers: event.fingers(),
                }));
            }
            InputEvent::GesturePinchUpdate { event } => {
                let delta = event.delta();
                self.send(UIEvent::Pinch(PinchPhase::Update {
                    delta: [delta.x, delta.y],
                    scale: event.scale(),
                    rotation: event.rotation(),
                }));
            }
            InputEvent::GesturePinchEnd { event } => {
                self.send(UIEvent::Pinch(PinchPhase::End {
                    cancelled: event.cancelled(),
                }));
            }
            _ => {}
        }
    }

    fn handle_key(&mut self, keycode: Keycode, pressed: bool) {
        // modifiers from before this key, like winit
        let modifiers = self.modifiers();
        let keysym = self.keyboard.key_get_one_sym(keycode);
        self.keyboard.update_key(
            keycode,
            if pressed {
                xkb::KeyDirection::Down
            } else {
                xkb::KeyDirection::Up
            },
        );

        if pressed {
            // the TTY can't be reached otherwise, since its keyboard is off while this runs
            if modifiers.ctrl && modifiers.alt && keysym == Keysym::BackSpace {
                log::warn!("Ctrl+Alt+Backspace: quitting");
                self.is_running
                    .store(false, std::sync::atomic::Ordering::Relaxed);
                return;
            }
            let vt = keysym.raw().wrapping_sub(Keysym::XF86_Switch_VT_1.raw());
            if vt < 12 {
                if let Err(err) = self.session.change_vt(vt as i32 + 1) {
                    log::error!("Couldn't switch VT: {err}");
                }
                return;
            }
        }

        self.send_key(keycode, keysym, modifiers, pressed);

        if pressed && self.keyboard.get_keymap().key_repeats(keycode) {
            self.start_repeat(keycode);
        } else if !pressed
            && self
                .repeat
                .is_some_and(|(repeating, _)| repeating == keycode)
        {
            self.stop_repeat();
        }
    }

    fn send_key(&self, keycode: Keycode, keysym: Keysym, modifiers: KeyModifiers, pressed: bool) {
        self.send(UIEvent::Key {
            symbol: key_symbol(keysym),
            modifiers,
            // xkb -> evdev
            raw_keycode: keycode.raw() - 8,
            pressed,
        });
    }

    /// Presses the key again every `REPEAT_INTERVAL`, after `REPEAT_DELAY`, until released
    fn start_repeat(&mut self, keycode: Keycode) {
        self.stop_repeat();
        let token = self
            .loop_handle
            .insert_source(
                Timer::from_duration(REPEAT_DELAY),
                move |_, &mut (), display: &mut Self| {
                    let keysym = display.keyboard.key_get_one_sym(keycode);
                    display.send_key(keycode, keysym, display.modifiers(), true);
                    TimeoutAction::ToDuration(REPEAT_INTERVAL)
                },
            )
            .unwrap();
        self.repeat = Some((keycode, token));
    }

    fn stop_repeat(&mut self) {
        if let Some((_, token)) = self.repeat.take() {
            self.loop_handle.remove(token);
        }
    }

    fn modifiers(&self) -> KeyModifiers {
        let active = |name| {
            self.keyboard
                .mod_name_is_active(name, xkb::STATE_MODS_EFFECTIVE)
        };
        KeyModifiers {
            ctrl: active(xkb::MOD_NAME_CTRL),
            alt: active(xkb::MOD_NAME_ALT),
            shift: active(xkb::MOD_NAME_SHIFT),
            caps_lock: active(xkb::MOD_NAME_CAPS),
            logo: active(xkb::MOD_NAME_LOGO),
        }
    }
}

/// Like the winit backend's `KeySymbol::try_from`: named keys, otherwise the key's character
/// (without Ctrl's control-character transform, so Ctrl+W is still `w`)
fn key_symbol(keysym: Keysym) -> Option<KeySymbol> {
    Some(match keysym {
        Keysym::Left => KeySymbol::ArrowKeyLeft,
        Keysym::Right => KeySymbol::ArrowKeyRight,
        Keysym::Up => KeySymbol::ArrowKeyUp,
        Keysym::Down => KeySymbol::ArrowKeyDown,
        Keysym::Return | Keysym::KP_Enter => KeySymbol::Enter,
        Keysym::Page_Down => KeySymbol::PageDown,
        Keysym::Page_Up => KeySymbol::PageUp,
        Keysym::BackSpace => KeySymbol::Backspace,
        Keysym::Escape => KeySymbol::Escape,
        Keysym::Tab | Keysym::ISO_Left_Tab => KeySymbol::Char('\t'),
        _ => KeySymbol::Char(keysym.key_char()?),
    })
}

/// The connector's EDID, if it has one
fn edid(drm: &DrmDevice, connector: connector::Handle) -> Option<Vec<u8>> {
    let properties = drm.get_properties(connector).ok()?;
    let (handles, values) = properties.as_props_and_values();
    let blob = handles.iter().zip(values).find_map(|(&handle, &value)| {
        let info = drm.get_property(handle).ok()?;
        (info.name().to_bytes() == b"EDID").then_some(value)
    })?;
    (blob != 0)
        .then(|| drm.get_property_blob(blob).ok())
        .flatten()
}

/// The connected connectors, at their preferred modes
fn connected_outputs(drm: &DrmDevice) -> Result<Vec<(connector::Info, Mode)>, String> {
    let resources = drm
        .resource_handles()
        .map_err(|err| format!("can't read DRM resources: {err}"))?;
    let outputs = resources
        .connectors()
        .iter()
        .filter_map(|&handle| drm.get_connector(handle, true).ok())
        .filter(|info| info.state() == connector::State::Connected)
        .filter_map(|info| {
            if info.modes().is_empty() {
                log::warn!(
                    "Connector {:?} is connected but has no modes",
                    info.handle()
                );
            }
            let mode = info
                .modes()
                .iter()
                .find(|mode| mode.mode_type().contains(ModeTypeFlags::PREFERRED))
                .or_else(|| info.modes().first())?;
            let mode = *mode;
            Some((info, mode))
        })
        .collect::<Vec<_>>();
    if outputs.is_empty() {
        return Err("no connected monitor".to_string());
    }
    Ok(outputs)
}

fn open_gpu(session: &mut LibSeatSession, seat: &str) -> Result<DrmDeviceFd, String> {
    let gpu_path = primary_gpu(seat)
        .ok()
        .flatten()
        .or_else(|| all_gpus(seat).ok()?.into_iter().next())
        .ok_or("no GPU found")?;
    let fd = session
        .open(
            &gpu_path,
            OFlags::RDWR | OFlags::CLOEXEC | OFlags::NOCTTY | OFlags::NONBLOCK,
        )
        .map_err(|err| format!("can't open {}: {err}", gpu_path.display()))?;
    let drm = DrmDeviceFd::new(DeviceFd::from(fd));
    log::info!(
        "Using {} ({:?})",
        gpu_path.display(),
        DrmNode::from_file(&drm).ok()
    );
    Ok(drm)
}

/// The formats wgpu can draw into as dmabufs for scanout
fn scanout_formats(gpu: &Gpu) -> Result<Vec<Format>, String> {
    // SAFETY: only queries
    let formats = unsafe { gpu.device.as_hal::<Vulkan>() }
        .map_or_default(|hal_device| unsafe { dmabuf::modifiers(&hal_device, SCANOUT_USAGE) })
        .into_iter()
        .flat_map(|modifier| {
            [Fourcc::Xrgb8888, Fourcc::Argb8888].map(|code| Format {
                code,
                modifier: modifier.into(),
            })
        })
        .collect::<Vec<_>>();
    if formats.is_empty() {
        return Err("wgpu can't draw into dmabufs (it needs Vulkan with \
            `VK_EXT_image_drm_format_modifier`)"
            .to_string());
    }
    Ok(formats)
}

/// From the XKB_DEFAULT_* environment variables, like smithay's seat keyboard
fn default_keymap() -> Result<xkb::Keymap, String> {
    xkb::Keymap::new_from_names(
        &xkb::Context::new(xkb::CONTEXT_NO_FLAGS),
        "",
        "",
        "",
        "",
        None,
        xkb::KEYMAP_COMPILE_NO_FLAGS,
    )
    .ok_or_else(|| "can't load the keymap".to_string())
}

#[expect(clippy::cast_sign_loss, reason = "mode timings are non-negative")]
fn refresh_millihertz(mode: &Mode) -> u32 {
    let (_, _, htotal) = mode.hsync();
    let (_, _, vtotal) = mode.vsync();
    let hz = f64::from(mode.clock()) * 1000.0
        / (f64::from(htotal) * f64::from(vtotal) * f64::from(mode.vscan().max(1)));
    (hz * 1000.0 + 0.5) as u32
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rect(color: f32, [left, top, right, bottom]: [i32; 4]) -> SceneElement {
        (
            UIPrimitiveElement::RoundRect(RoundRect {
                corner_radius: 0.0,
                border_width: 0.0,
                main_color: [color, 0.0, 0.0, 1.0],
                border_color: [0.0; 4],
            }),
            DisplayAreaPx::new(left, top, right, bottom),
            None,
        )
    }

    #[test]
    fn damage_by_buffer_age() {
        let shown = DisplayAreaPx::new(0, 0, 100, 100);
        let frame = |at: i32| vec![rect(0.0, [0, 0, 100, 100]), rect(1.0, [at, 0, at + 10, 10])];
        let mut history = History::default();
        // nothing known: all
        assert_eq!(history.next(frame(0), shown, 1), None);
        let areas = |lefts: &[i32]| {
            let mut region = Region::default();
            for &left in lefts {
                region.add(DisplayAreaPx::new(left, 0, left + 10, 10));
            }
            Some(region)
        };
        // a buffer one frame old: this change
        assert_eq!(history.next(frame(20), shown, 1), areas(&[0, 20]));
        // two frames old: both changes
        assert_eq!(history.next(frame(40), shown, 2), areas(&[0, 20, 40]));
        // unknown age, or older than kept: all
        assert_eq!(history.next(frame(40), shown, 0), None);
        assert_eq!(history.next(frame(40), shown, MAX_AGE as u8 + 1), None);
        // unchanged: nothing
        assert_eq!(history.next(frame(40), shown, 1), areas(&[]));
        history.forget();
        assert_eq!(history.next(frame(40), shown, 1), None);
    }
}
