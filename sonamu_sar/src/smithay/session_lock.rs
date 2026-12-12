//! ext-session-lock (#180, eg swaylock): while locked, only the locker's surfaces are drawn and get input.
//! A locker that dies without unlocking leaves the screens black until another locks.

use super::SmithayState;
use crate::runner::AppletRunner;
use smithay::{
    output::Output,
    reexports::wayland_server::protocol::wl_output::WlOutput,
    utils::{Logical, Physical, Point, Size},
    wayland::session_lock::{
        LockSurface, SessionLockHandler, SessionLockManagerState, SessionLocker,
    },
};
use sonamu_ui::{
    color::Color,
    ui_element::{Style, UIElement, UITree},
};

#[derive(Debug)]
pub(super) struct SessionLock {
    state: SessionLockManagerState,
    locked: bool,
    /// Confirmed once a locked frame is presented, so nothing of the session shows after `locked`
    pending: Option<SessionLocker>,
    /// A frame has been drawn locked since `pending` came
    drawn: bool,
    surfaces: Vec<(LockSurface, Output)>,
}

impl SessionLock {
    pub(super) fn new(display_handle: &super::DisplayHandle) -> Self {
        Self {
            state: SessionLockManagerState::new::<AppletRunner, _>(display_handle, |_| true),
            locked: false,
            pending: None,
            drawn: false,
            surfaces: Vec::new(),
        }
    }
}

impl SmithayState {
    pub(crate) fn is_locked(&self) -> bool {
        self.session_lock.locked
    }

    /// The live lock surfaces and their screens' indices
    fn lock_surfaces(&self) -> impl Iterator<Item = (&LockSurface, usize)> {
        self.session_lock
            .surfaces
            .iter()
            .filter(|(surface, _)| surface.alive())
            .filter_map(|(surface, output)| {
                let screen = self.outputs.iter().position(|o| o == output)?;
                Some((surface, screen))
            })
    }

    /// Tells each lock surface its screen's size (after the screens change)
    pub(crate) fn configure_lock_surfaces(&self) {
        for (surface, screen) in self.lock_surfaces() {
            self.configure_lock_surface(surface, screen);
        }
    }

    fn configure_lock_surface(&self, surface: &LockSurface, screen: usize) {
        let size = self.screen_logical(self.screen(screen)).size;
        surface.with_pending_state(|state| {
            state.size = Some(Size::from((
                size.w.max(1).cast_unsigned(),
                size.h.max(1).cast_unsigned(),
            )));
        });
        surface.send_configure();
    }

    /// The lock surface that gets the keys: the one on the pointer's screen, else the first
    pub(super) fn lock_keyboard_surface(&self, pointer: [f64; 2]) -> Option<LockSurface> {
        let screen = self.screen_at(pointer);
        self.lock_surfaces()
            .find(|&(_, index)| Some(index) == screen)
            .or_else(|| self.lock_surfaces().next())
            .map(|(surface, _)| surface.clone())
    }

    /// The lock surfaces on black, over the whole window
    pub(crate) fn lock_elements(&self, device: &wgpu::Device, queue: &wgpu::Queue) -> UITree {
        let size = self.screens_extent();
        let mut elements = vec![UITree::leaf_styled(
            UIElement::Backgrounded(Color::BLACK),
            Style::absolute([0.0, 0.0], size),
        )];
        for (surface, screen) in self.lock_surfaces() {
            let origin = self.screen_logical(self.screen(screen)).loc;
            let layers = Self::surface_tree_layers(surface.wl_surface(), origin);
            let cursor = self.wl_cursor(&layers);
            elements.push(
                UITree::new_container_styled(
                    Style::absolute([0.0, 0.0], size),
                    self.layers_to_textures(layers, None, device, queue),
                )
                .with_cursor(cursor),
            );
        }
        UITree::new_container(elements)
    }

    /// The lock surface under `position` (window px), and its origin
    fn lock_surface_under(
        &self,
        position: [f64; 2],
    ) -> Option<(
        smithay::reexports::wayland_server::protocol::wl_surface::WlSurface,
        Point<f64, Logical>,
    )> {
        let point = Point::<f64, Physical>::from((position[0], position[1])).to_logical(self.scale);
        self.lock_surfaces().find_map(|(surface, screen)| {
            let origin = self.screen_logical(self.screen(screen)).loc;
            Self::layer_hit(
                Self::surface_tree_layers(surface.wl_surface(), origin),
                point,
            )
        })
    }

    /// After a redraw: a locked frame is on its way
    pub(crate) fn lock_drawn(&mut self) {
        if self.session_lock.locked {
            self.session_lock.drawn = true;
        }
    }

    /// Confirms a pending lock if a locked frame was drawn
    fn confirm_lock(&mut self) -> bool {
        if self.session_lock.drawn
            && let Some(locker) = self.session_lock.pending.take()
        {
            locker.lock();
            return true;
        }
        false
    }

    /// Frame callbacks' surfaces
    pub(super) fn lock_roots(
        &self,
    ) -> impl Iterator<Item = &smithay::reexports::wayland_server::protocol::wl_surface::WlSurface>
    {
        self.lock_surfaces()
            .map(|(surface, _)| surface.wl_surface())
    }
}

impl AppletRunner {
    /// After a frame is presented: frame callbacks, and confirms a pending lock if it was locked
    pub(crate) fn frame_presented(&mut self) {
        self.smithay_state.frame_presented();
        if self.smithay_state.confirm_lock() {
            self.session_locked();
        }
    }

    /// While locked, input goes only to lock surfaces: the mouse to the one under it, keys to the keyboard's
    pub(crate) fn locked_input(&mut self, event: &sonamu_ui::ui_event::UIEvent) {
        use sonamu_ui::ui_event::{MouseEventKind, UIEvent};
        match *event {
            UIEvent::Mouse(mouse) => {
                let state = &self.smithay_state;
                let focus = state.lock_surface_under(mouse.position);
                let location = Point::<f64, Physical>::from((mouse.position[0], mouse.position[1]))
                    .to_logical(state.scale);
                if matches!(mouse.kind, MouseEventKind::Button { pressed: true, .. }) {
                    self.focus_lock_surface();
                }
                self.send_wl_mouse(location, focus, mouse.kind, mouse.time_msec);
            }
            UIEvent::Key {
                raw_keycode,
                pressed: true,
                ..
            } => {
                self.focus_lock_surface();
                // evdev -> xkb
                self.press_wl_key(raw_keycode + 8);
            }
            _ => {}
        }
    }

    /// Gives the keyboard to the lock surface that should have it, or to nothing
    pub(super) fn focus_lock_surface(&mut self) {
        let surface = self
            .smithay_state
            .lock_keyboard_surface(self.pointer_position)
            .map(|surface| surface.wl_surface().clone());
        let keyboard = self.smithay_state.seat.get_keyboard().unwrap();
        if keyboard.current_focus() != surface {
            keyboard.set_focus(self, surface, smithay::utils::SERIAL_COUNTER.next_serial());
        }
    }
}

impl SessionLockHandler for AppletRunner {
    fn lock_state(&mut self) -> &mut SessionLockManagerState {
        &mut self.smithay_state.session_lock.state
    }

    /// Blanks the screens at once; confirmed after a locked frame is presented (`confirm_lock`)
    fn lock(&mut self, confirmation: SessionLocker) {
        let lock = &mut self.smithay_state.session_lock;
        lock.locked = true;
        // a replaced one is told it failed
        lock.pending = Some(confirmation);
        lock.drawn = false;
        lock.surfaces.retain(|(surface, _)| surface.alive());
        self.unset_fullscreen();
        self.focus_lock_surface();
        // the pointer leaves the session's surfaces, which ends grabs and pointer locks
        let location = self
            .smithay_state
            .seat
            .get_pointer()
            .unwrap()
            .current_location();
        self.send_wl_mouse(
            location,
            None,
            sonamu_ui::ui_event::MouseEventKind::Motion,
            None,
        );
        self.needs_redraw = true;
    }

    fn unlock(&mut self) {
        let lock = &mut self.smithay_state.session_lock;
        lock.locked = false;
        lock.pending = None;
        lock.surfaces.clear();
        self.focus_wl_keyboard(self.smithay_state.wl_target);
        self.needs_redraw = true;
    }

    fn new_surface(&mut self, surface: LockSurface, output: WlOutput) {
        let Some(output) = Output::from_resource(&output) else {
            return;
        };
        // an output gone meanwhile: never shown
        if let Some(screen) = self.smithay_state.outputs.iter().position(|o| *o == output) {
            self.smithay_state
                .enter_screen(surface.wl_surface(), screen);
            self.smithay_state.configure_lock_surface(&surface, screen);
        }
        self.smithay_state
            .session_lock
            .surfaces
            .push((surface, output));
        self.focus_lock_surface();
        self.needs_redraw = true;
    }
}
