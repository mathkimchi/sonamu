//! wlr-layer-shell: surfaces anchored to the output's edges (eg status bars, wallpapers).
//! They are not in the node tree: they're drawn under or over the root's content,
//! and their exclusive zones shrink the area the root's content gets.

use super::{Layer as SurfaceLayer, SmithayState};
use crate::runner::AppletRunner;
use smithay::{
    backend::input::KeyState,
    desktop::{PopupKind, PopupManager, find_popup_root_surface},
    output::Output,
    reexports::wayland_server::{
        Resource as _,
        protocol::{wl_output::WlOutput, wl_surface::WlSurface},
    },
    utils::{Logical, Physical, Point, Rectangle, Size},
    wayland::{
        compositor::with_states,
        shell::{
            wlr_layer::{
                Anchor, ExclusiveZone, KeyboardInteractivity, Layer, LayerSurface,
                LayerSurfaceCachedState, LayerSurfaceData, WlrLayerShellHandler,
                WlrLayerShellState,
            },
            xdg::PopupSurface,
        },
    },
};
use sonamu_ui::{
    display_units::ToPx,
    ui_element::{Style, UITree},
    ui_event::{MouseEvent, MouseEventKind},
};

/// A layer surface after layout
#[derive(Debug)]
pub(super) struct LayerPlacement {
    surface: LayerSurface,
    layer: Layer,
    /// In the window's logical units, in its output's screen
    rect: Rectangle<i32, Logical>,
    /// Its state when placed
    state: LayerSurfaceCachedState,
}

/// The edge that the exclusive zone is measured from, if the anchor allows one
fn exclusive_edge(state: &LayerSurfaceCachedState) -> Option<Anchor> {
    let anchor = state.anchor;
    if let Some(edge) = state.exclusive_edge
        && anchor.contains(edge)
    {
        return Some(edge);
    }
    let (horizontal, vertical) = (Anchor::LEFT | Anchor::RIGHT, Anchor::TOP | Anchor::BOTTOM);
    [
        (Anchor::TOP, horizontal),
        (Anchor::BOTTOM, horizontal),
        (Anchor::LEFT, vertical),
        (Anchor::RIGHT, vertical),
    ]
    .into_iter()
    .find(|&(edge, perpendicular)| {
        // the edge alone, or with both perpendicular edges
        anchor == edge || anchor == edge | perpendicular
    })
    .map(|(edge, _)| edge)
}

/// Client-given lengths (sizes, margins, zones) are kept within this, so sums of them can't overflow
const MAX_LEN: i32 = 1 << 24;

/// The state with its lengths within `MAX_LEN`
fn bounded(mut state: LayerSurfaceCachedState) -> LayerSurfaceCachedState {
    // smithay casts the size from a `u32`, so a negative one is a huge one
    for len in [&mut state.size.w, &mut state.size.h] {
        *len = len
            .cast_unsigned()
            .min(MAX_LEN.cast_unsigned())
            .cast_signed();
    }
    let margin = &mut state.margin;
    for len in [
        &mut margin.top,
        &mut margin.bottom,
        &mut margin.left,
        &mut margin.right,
    ] {
        *len = (*len).clamp(-MAX_LEN, MAX_LEN);
    }
    state
}

/// `usable` less `zone` at its `edge` (a layer surface's exclusive zone and margin): it only shrinks, to nothing
/// at most
fn without_zone(
    mut usable: Rectangle<i32, Logical>,
    edge: Anchor,
    zone: i32,
) -> Rectangle<i32, Logical> {
    let (loc, len) = if edge == Anchor::TOP || edge == Anchor::BOTTOM {
        (&mut usable.loc.y, &mut usable.size.h)
    } else {
        (&mut usable.loc.x, &mut usable.size.w)
    };
    let taken = zone.clamp(0, (*len).max(0));
    *len -= taken;
    if edge == Anchor::TOP || edge == Anchor::LEFT {
        *loc += taken;
    }
    usable
}

/// Where along one axis (`start`/`end` anchors) a surface goes in `bounds`, like wlroots
fn place_axis(
    bounds: (i32, i32),
    requested: i32,
    (start, end): (bool, bool),
    (margin_start, margin_end): (i32, i32),
) -> (i32, i32) {
    let (bounds_start, bounds_len) = bounds;
    let len = if requested == 0 {
        (bounds_len - margin_start - margin_end).max(1)
    } else {
        requested
    };
    let pos = match (start, end) {
        (true, true) => {
            bounds_start + margin_start + (bounds_len - margin_start - margin_end - len) / 2
        }
        (true, false) => bounds_start + margin_start,
        (false, true) => bounds_start + bounds_len - len - margin_end,
        (false, false) => bounds_start + (bounds_len - len) / 2,
    };
    (pos, len)
}

impl SmithayState {
    pub(super) fn new_layer_shell_state(
        display_handle: &super::DisplayHandle,
    ) -> WlrLayerShellState {
        WlrLayerShellState::new::<AppletRunner>(display_handle)
    }

    /// The area left for the root's content on each screen (`[x, y, width, height]`, window px), by `screens`
    pub fn content_areas(&self) -> Vec<[u32; 4]> {
        let to_px = |logical: i32| (f64::from(logical) * self.scale).round().to_px();
        self.usable_areas
            .iter()
            .map(|usable| [usable.loc.x, usable.loc.y, usable.size.w, usable.size.h].map(to_px))
            .collect()
    }

    /// Places the layer surfaces on their outputs and shrinks each screen's usable area by their exclusive zones
    /// (like wlroots), telling each surface its size. Returns whether a usable area changed.
    ///
    /// TODO: one pass per layer, so a surface isn't shrunk by a later one in its own layer
    pub fn arrange_layers(&mut self) -> bool {
        let mut usable_areas = Vec::new();
        // by screen, then topmost layer first
        let mut placements = Vec::new();

        for (index, &screen) in self.screens.iter().enumerate().take(self.outputs.len()) {
            let full = self.screen_logical(screen);
            let mut usable = full;
            for layer in [Layer::Overlay, Layer::Top, Layer::Bottom, Layer::Background] {
                for surface in &self.layer_surfaces {
                    let state = surface.with_cached_state(|state| bounded(*state));
                    if state.layer != layer || self.layer_screen(surface.wl_surface()) != index {
                        continue;
                    }
                    // `DontCare` surfaces ignore other zones
                    let bounds = if state.exclusive_zone == ExclusiveZone::DontCare {
                        full
                    } else {
                        usable
                    };
                    let anchor = state.anchor;
                    let margin = state.margin;
                    let (x, w) = place_axis(
                        (bounds.loc.x, bounds.size.w),
                        state.size.w,
                        (
                            anchor.contains(Anchor::LEFT),
                            anchor.contains(Anchor::RIGHT),
                        ),
                        (margin.left, margin.right),
                    );
                    let (y, h) = place_axis(
                        (bounds.loc.y, bounds.size.h),
                        state.size.h,
                        (
                            anchor.contains(Anchor::TOP),
                            anchor.contains(Anchor::BOTTOM),
                        ),
                        (margin.top, margin.bottom),
                    );

                    if let ExclusiveZone::Exclusive(zone) = state.exclusive_zone
                        && let Some(edge) = exclusive_edge(&state)
                    {
                        let zone = zone.min(MAX_LEN.cast_unsigned()).cast_signed();
                        let margin = if edge == Anchor::TOP {
                            margin.top
                        } else if edge == Anchor::BOTTOM {
                            margin.bottom
                        } else if edge == Anchor::LEFT {
                            margin.left
                        } else {
                            margin.right
                        };
                        usable = without_zone(usable, edge, zone + margin);
                    }

                    placements.push(LayerPlacement {
                        surface: surface.clone(),
                        layer,
                        rect: Rectangle::new(Point::from((x, y)), Size::from((w, h))),
                        state,
                    });
                }
            }
            usable_areas.push(usable);
        }

        for placement in &placements {
            placement
                .surface
                .with_pending_state(|state| state.size = Some(placement.rect.size));
            placement.surface.send_pending_configure();
        }
        self.layer_placements = placements;

        let changed = self.usable_areas != usable_areas;
        self.usable_areas = usable_areas;
        changed
    }

    /// Drawn in the window's px; the textures are absolute in the container they're put in.
    /// `below` is the background and bottom layers, otherwise top and overlay.
    pub fn layer_surface_elements(
        &self,
        below: bool,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
    ) -> Vec<UITree> {
        // absolute, or the wrappers would take up places in the flow and push the root's content aside
        let size = self.screens_extent();
        // `layer_placements` is topmost first
        self.layer_placements
            .iter()
            .rev()
            .filter(|placement| {
                matches!(placement.layer, Layer::Background | Layer::Bottom) == below
                    // under the fullscreen toplevel
                    && !(self.fullscreen.is_some() && placement.layer == Layer::Top)
            })
            .map(|placement| {
                let layers = Self::layer_tree_layers(placement);
                let cursor = self.wl_cursor(&layers);
                UITree::new_container_styled(
                    Style::absolute([0.0, 0.0], size),
                    self.layers_to_textures(layers, None, device, queue),
                )
                .with_cursor(cursor)
            })
            .collect()
    }

    /// The surfaces of a layer surface (itself, subsurfaces, then popups), placed in the output
    fn layer_tree_layers(placement: &LayerPlacement) -> Vec<SurfaceLayer> {
        let root = placement.surface.wl_surface();
        let mut layers = Self::surface_tree_layers(root, placement.rect.loc);
        for (popup, offset) in PopupManager::popups_for_surface(root) {
            let origin = placement.rect.loc + offset - popup.geometry().loc;
            layers.extend(Self::surface_tree_layers(popup.wl_surface(), origin));
        }
        layers
    }

    /// Where the layer surface (or floating toplevel) is in the window, if `root` is one that has been placed
    pub(super) fn layer_rect(&self, root: &WlSurface) -> Option<Rectangle<i32, Logical>> {
        self.layer_placements
            .iter()
            .find(|placement| placement.surface.wl_surface() == root)
            .map(|placement| placement.rect)
            .or_else(|| self.floating_rect(root))
    }

    /// The topmost floating toplevel or layer surface surface under `position` (window px), and its origin
    /// (output logical units). Background and bottom layers are only hit outside the root's content.
    fn layer_surface_under(&self, position: [f64; 2]) -> Option<(WlSurface, Point<f64, Logical>)> {
        let point = Point::<f64, Physical>::from((position[0], position[1])).to_logical(self.scale);
        if let Some(hit) = self
            .floating_roots()
            .rev()
            .find_map(|root| Self::layer_hit(self.floating_layers(root), point))
        {
            return Some(hit);
        }
        let in_content = self
            .usable_areas
            .iter()
            .any(|usable| usable.to_f64().contains(point));
        self.layer_placements.iter().find_map(|placement| {
            if in_content && matches!(placement.layer, Layer::Background | Layer::Bottom) {
                return None;
            }
            // only overlay layers are over a fullscreen toplevel
            if self.fullscreen.is_some() && placement.layer != Layer::Overlay {
                return None;
            }
            Self::layer_hit(Self::layer_tree_layers(placement), point)
        })
    }

    /// Whether the layer surface (not an exclusive one) or floating toplevel can take the keyboard when clicked
    fn takes_keyboard(&self, root: &WlSurface) -> bool {
        self.layer_placements.iter().any(|placement| {
            placement.surface.wl_surface() == root
                && placement
                    .surface
                    .with_cached_state(|state| state.keyboard_interactivity)
                    != KeyboardInteractivity::None
        }) || self.floating_roots().any(|floating| floating == root)
    }

    /// The layer surface that has the keyboard: the topmost exclusive one on the top or overlay layer,
    /// else the one that was clicked and takes the keyboard
    pub(super) fn keyboard_layer(&self) -> Option<WlSurface> {
        self.layer_placements
            .iter()
            .find(|placement| {
                matches!(placement.layer, Layer::Top | Layer::Overlay)
                    && placement
                        .surface
                        .with_cached_state(|state| state.keyboard_interactivity)
                        == KeyboardInteractivity::Exclusive
            })
            .map(|placement| placement.surface.wl_surface().clone())
            .or_else(|| {
                self.layer_focus
                    .clone()
                    .filter(|surface| surface.is_alive() && self.takes_keyboard(surface))
            })
    }

    /// The screen of the layer surface or floating toplevel `root`
    pub(super) fn layer_or_floating_screen(&self, root: &WlSurface) -> [u32; 4] {
        self.screen(
            self.floating_screen(root)
                .unwrap_or_else(|| self.layer_screen(root)),
        )
    }

    /// Whether a surface is a layer surface (placed or not)
    pub(super) fn is_layer_surface(&self, surface: &WlSurface) -> bool {
        self.layer_shell_state
            .layer_surfaces()
            .any(|layer_surface| layer_surface.wl_surface() == surface)
    }
}

impl AppletRunner {
    /// Called when a layer surface commits: the first commit (or the first after unmapping) makes it placed,
    /// unmapping unplaces it, and its state may have changed
    pub(super) fn layer_surface_committed(&mut self, surface: &WlSurface) {
        let state = &mut self.smithay_state;
        if !state.is_layer_surface(surface) {
            return;
        }
        if let Some(index) = state
            .layer_surfaces
            .iter()
            .position(|layer_surface| layer_surface.wl_surface() == surface)
        {
            // a null buffer unmaps it, so it isn't placed (or configured) until its next commit.
            // Smithay also resets its state (size 0, no anchors), but wlroots keeps it and clients
            // like wshowkeys rely on that, committing again without setting it.
            let unmapped = with_states(surface, |states| {
                let data = states.data_map.get::<LayerSurfaceData>().unwrap();
                if data.lock().unwrap().initial_configure_sent {
                    return false;
                }
                if let Some(placement) = state
                    .layer_placements
                    .iter()
                    .find(|placement| placement.surface.wl_surface() == surface)
                {
                    *states
                        .cached_state
                        .get::<LayerSurfaceCachedState>()
                        .pending() = LayerSurfaceCachedState {
                        last_acked: None,
                        ..placement.state
                    };
                }
                true
            });
            if unmapped {
                state.layer_surfaces.remove(index);
            }
        } else {
            let Some(layer_surface) = state
                .layer_shell_state
                .layer_surfaces()
                .find(|layer_surface| layer_surface.wl_surface() == surface)
            else {
                return;
            };
            state.layer_surfaces.push(layer_surface);
        }
        self.relayout();
    }

    /// Arranges the layer surfaces, and tells the root if its area changed
    pub(crate) fn relayout(&mut self) {
        if self.smithay_state.arrange_layers() {
            self.send_content_size();
        }
        self.refresh_keyboard_focus();
        self.needs_redraw = true;
    }

    /// Gives the keyboard to the layer surface that should have it, or back to Sonamu's focus if something else
    /// than a tile has it: a layer surface or floating toplevel that shouldn't, or one that's gone
    pub(super) fn refresh_keyboard_focus(&mut self) {
        if self.smithay_state.is_locked() {
            self.focus_lock_surface();
            return;
        }
        if let Some(layer) = self.smithay_state.keyboard_layer() {
            self.focus_wl_keyboard_on(layer);
            return;
        }
        let state = &self.smithay_state;
        let layer_focused = state
            .seat
            .get_keyboard()
            .and_then(|keyboard| keyboard.current_focus())
            .is_some_and(|focus| {
                let root = state
                    .popup_manager
                    .find_popup(&focus)
                    .and_then(|popup| find_popup_root_surface(&popup).ok())
                    .unwrap_or(focus);
                state.surface_id_of(&root).is_none()
            });
        if layer_focused {
            self.focus_wl_keyboard(self.smithay_state.wl_target);
        }
    }

    /// Sends the mouse event (in window px) to the layer surface under it, or that a pressed button is held on.
    /// Returns false if there is none, for the root.
    pub(crate) fn layer_mouse(&mut self, event: &MouseEvent) -> bool {
        let state = &mut self.smithay_state;
        let hit = state.layer_surface_under(event.position);
        // a held button keeps the pointer on its surface
        let focus = if state.layer_buttons_down > 0 {
            state
                .pointer_focus
                .clone()
                .filter(|(surface, _)| surface.is_alive())
                .or(hit)
        } else {
            hit
        };
        let pressed = matches!(event.kind, MouseEventKind::Button { pressed: true, .. });
        let released = matches!(event.kind, MouseEventKind::Button { pressed: false, .. });
        let location = Point::<f64, Physical>::from((event.position[0], event.position[1]))
            .to_logical(state.scale);

        let Some(focus) = focus else {
            // the surface a button was held on is gone
            state.layer_buttons_down = 0;
            // clicking elsewhere takes the keyboard back
            let lost_keyboard = pressed && state.layer_focus.take().is_some();
            let left = std::mem::take(&mut state.pointer_on_layer);
            if left {
                self.send_wl_mouse(location, None, MouseEventKind::Motion, event.time_msec);
            }
            if lost_keyboard {
                self.refresh_keyboard_focus();
            }
            return false;
        };
        state.pointer_on_layer = true;
        if released {
            state.layer_buttons_down = state.layer_buttons_down.saturating_sub(1);
        }
        if pressed {
            state.layer_buttons_down += 1;
            let root = state
                .popup_manager
                .find_popup(&focus.0)
                .and_then(|popup| find_popup_root_surface(&popup).ok())
                .unwrap_or_else(|| focus.0.clone());
            if state.takes_keyboard(&root) {
                state.layer_focus = Some(root.clone());
                self.focus_wl_keyboard_on(root);
            }
        }
        self.send_wl_mouse(location, Some(focus), event.kind, event.time_msec);
        true
    }

    /// Sends a key press (evdev code) to the layer surface that has the keyboard.
    /// Returns false if there is none, for the root.
    pub(crate) fn layer_key_press(&mut self, raw_keycode: u32) -> bool {
        if self.smithay_state.keyboard_layer().is_none() {
            return false;
        }
        // evdev -> xkb
        self.wl_key_input(raw_keycode + 8, KeyState::Pressed);
        true
    }
}

impl WlrLayerShellHandler for AppletRunner {
    fn shell_state(&mut self) -> &mut WlrLayerShellState {
        &mut self.smithay_state.layer_shell_state
    }

    /// Placed (and told its size) on its first commit
    fn new_layer_surface(
        &mut self,
        surface: LayerSurface,
        output: Option<WlOutput>,
        _layer: Layer,
        _namespace: String,
    ) {
        self.smithay_state.set_layer_output(
            surface.wl_surface(),
            output.as_ref().and_then(Output::from_resource),
            self.pointer_position,
        );
    }

    fn new_popup(&mut self, _parent: LayerSurface, popup: PopupSurface) {
        // the same as an xdg toplevel's popup
        self.smithay_state.unconstrain_popup(&popup);
        if let Err(err) = self
            .smithay_state
            .popup_manager
            .track_popup(PopupKind::from(popup))
        {
            eprintln!("Failed to track a popup: {err}");
        }
    }

    fn layer_destroyed(&mut self, surface: LayerSurface) {
        self.smithay_state
            .layer_surfaces
            .retain(|layer_surface| *layer_surface != surface);
        self.relayout();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn usable() -> Rectangle<i32, Logical> {
        Rectangle::new((0, 0).into(), (1000, 800).into())
    }

    #[test]
    fn a_zone_shrinks_from_its_edge() {
        let rect = |x, y, w, h| Rectangle::new((x, y).into(), (w, h).into());
        assert_eq!(
            without_zone(usable(), Anchor::TOP, 30),
            rect(0, 30, 1000, 770)
        );
        assert_eq!(
            without_zone(usable(), Anchor::BOTTOM, 30),
            rect(0, 0, 1000, 770)
        );
        assert_eq!(
            without_zone(usable(), Anchor::LEFT, 30),
            rect(30, 0, 970, 800)
        );
        assert_eq!(
            without_zone(usable(), Anchor::RIGHT, 30),
            rect(0, 0, 970, 800)
        );
    }

    /// A margin more negative than the zone doesn't grow the area; a zone larger than it empties it
    #[test]
    fn a_zone_never_grows_the_area_or_takes_more_than_it() {
        assert_eq!(without_zone(usable(), Anchor::TOP, -40), usable());
        let emptied = without_zone(usable(), Anchor::LEFT, MAX_LEN * 2);
        assert_eq!(emptied.size.w, 0);
        assert_eq!(emptied.loc.x, 1000);
        // nothing left to take
        assert_eq!(without_zone(emptied, Anchor::RIGHT, 10), emptied);
    }

    #[test]
    fn extreme_lengths_place_without_overflow() {
        let mut state = LayerSurfaceCachedState {
            margin: smithay::wayland::shell::wlr_layer::Margins {
                top: i32::MIN,
                right: i32::MAX,
                bottom: i32::MAX,
                left: i32::MIN,
            },
            ..Default::default()
        };
        // as smithay casts a `u32` width of `i32::MAX as u32 + 1`
        state.size.w = i32::MAX;
        state.size.h = i32::MIN;
        let state = bounded(state);
        assert_eq!(state.size, (MAX_LEN, MAX_LEN).into());
        for anchors in [(true, true), (true, false), (false, true), (false, false)] {
            place_axis(
                (0, 1000),
                state.size.w,
                anchors,
                (state.margin.left, state.margin.right),
            );
            place_axis(
                (0, 800),
                state.size.h,
                anchors,
                (state.margin.top, state.margin.bottom),
            );
        }
    }
}
