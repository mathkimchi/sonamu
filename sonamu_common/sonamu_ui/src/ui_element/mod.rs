use crate::{
    color::Color,
    display_units::{DisplayArea, DisplayAreaPx, DisplayContainerSize, ToPx},
};
pub use smithay::reexports::winit::cursor::CursorIcon;
use std::collections::HashMap;
use std::sync::{
    Arc,
    atomic::{AtomicU64, Ordering},
};
use wgpu::TextureView;

mod char_grid;
pub use char_grid::*;
mod style;
pub use style::*;

#[derive(Debug, Clone, Copy)]
pub struct RoundRect {
    pub corner_radius: f32,
    /// Eats into content
    pub border_width: f32,
    /// I think this should be rgba?
    /// REVIEW: confirm or deny above
    pub main_color: [f32; 4],
    pub border_color: [f32; 4],
}

/// Pixels for `UIElement::Image`: sRGB RGBA8, row-major, not premultiplied.
/// Cheap to clone; the renderer uploads each image once, while it is drawn every frame.
#[derive(Debug, Clone)]
pub struct Image(Arc<ImageData>);
#[derive(Debug)]
struct ImageData {
    /// Unique per `Image::new`, so equal images compare without their pixels
    id: u64,
    width: u32,
    height: u32,
    rgba: Box<[u8]>,
}
impl Image {
    /// `None` if `rgba` isn't `width * height * 4` bytes
    #[must_use]
    pub fn new(width: u32, height: u32, rgba: Vec<u8>) -> Option<Self> {
        static NEXT_ID: AtomicU64 = AtomicU64::new(0);
        (rgba.len() == width as usize * height as usize * 4).then(|| {
            Self(Arc::new(ImageData {
                id: NEXT_ID.fetch_add(1, Ordering::Relaxed),
                width,
                height,
                rgba: rgba.into(),
            }))
        })
    }

    #[must_use]
    pub fn id(&self) -> u64 {
        self.0.id
    }

    #[must_use]
    pub fn size(&self) -> [u32; 2] {
        [self.0.width, self.0.height]
    }

    #[must_use]
    pub fn rgba(&self) -> &[u8] {
        &self.0.rgba
    }
}
impl PartialEq for Image {
    fn eq(&self, other: &Self) -> bool {
        self.id() == other.id()
    }
}

/// What a primitive is cut to: `area`, and the rounded rect `rounded` with corners `radius`
/// (eg the inside of a rounded border, which an inner box can cut further without losing its corners)
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Clip {
    pub area: DisplayAreaPx,
    pub rounded: DisplayAreaPx,
    pub radius: f32,
}

/// Areas of nodes that set a cursor, parents before children
#[derive(Debug, Clone, Default)]
pub struct CursorAreas(pub Vec<(Cursor, DisplayAreaPx)>);
impl CursorAreas {
    /// The cursor of the topmost node under `position` that sets one
    pub fn cursor_at(&self, [x, y]: [f64; 2]) -> Option<&Cursor> {
        self.0
            .iter()
            .rev()
            .find(|(_, DisplayAreaPx([[left, top], [right, bot]]))| {
                (f64::from(*left)..f64::from(*right)).contains(&x)
                    && (f64::from(*top)..f64::from(*bot)).contains(&y)
            })
            .map(|(cursor, _)| cursor)
    }
}

/// Where laid out positions are drawn: `position * scale + offset`
#[derive(Debug, Clone, Copy)]
struct Transform {
    scale: f32,
    offset: [f32; 2],
}
impl Transform {
    const IDENTITY: Self = Self {
        scale: 1.0,
        offset: [0.0, 0.0],
    };

    fn apply(self, [x, y]: [f32; 2]) -> [f32; 2] {
        [
            x * self.scale + self.offset[0],
            y * self.scale + self.offset[1],
        ]
    }
}

/// What each taffy node holds while laying out
type NodeContext = (UIElement, Option<Cursor>);

/// A GPU texture to draw
#[derive(Debug, Clone, PartialEq)]
pub struct TextureElement {
    pub view: TextureView,
    /// Its alpha is ignored, drawn as 1 (eg a wl client's `Xrgb8888` buffer, whose X byte may be anything)
    pub opaque: bool,
    /// Its levels, drawn instead of `view` when drawn small
    pub mipmaps: Option<Arc<crate::mipmaps::Lazy>>,
    /// Fills it, done by the renderer before it's drawn
    pub pending: Option<Arc<Pending>>,
}
impl TextureElement {
    /// Drawn from its first level; the others are made once it's drawn small (`mipmaps::Lazy`)
    #[must_use]
    pub fn with_lazy_mipmaps(texture: wgpu::Texture, opaque: bool) -> Self {
        let view = texture.create_view(&wgpu::TextureViewDescriptor {
            mip_level_count: Some(1),
            ..Default::default()
        });
        Self {
            view,
            opaque,
            mipmaps: (texture.mip_level_count() > 1)
                .then(|| Arc::new(crate::mipmaps::Lazy::new(texture))),
            pending: None,
        }
    }

    /// Filled by `work` when first drawn
    #[must_use]
    pub fn with_pending(mut self, work: impl GpuWork + 'static) -> Self {
        self.pending = Some(Arc::new(Pending(std::sync::Mutex::new(Some(Box::new(
            work,
        ))))));
        self
    }
}

/// GPU work a texture needs before it's drawn, encoded by the renderer into its own submission: submitting
/// from another thread waits for the renderer's (eg while it presents). Dropped once submitted.
pub trait GpuWork: Send {
    fn encode(&self, encoder: &mut wgpu::CommandEncoder);
}

/// A copy into a texture
pub struct PendingCopy {
    pub source: wgpu::Texture,
    pub destination: wgpu::Texture,
    /// Each region's origin in `source`, origin in `destination`, and size
    pub regions: Vec<([u32; 2], [u32; 2], [u32; 2])>,
    /// Kept until the copy is submitted (eg the client's buffer, released when dropped)
    pub keep: Box<dyn std::any::Any + Send + Sync>,
}
impl GpuWork for PendingCopy {
    fn encode(&self, encoder: &mut wgpu::CommandEncoder) {
        for &([sx, sy], [dx, dy], [width, height]) in &self.regions {
            encoder.copy_texture_to_texture(
                wgpu::TexelCopyTextureInfo {
                    texture: &self.source,
                    mip_level: 0,
                    origin: wgpu::Origin3d { x: sx, y: sy, z: 0 },
                    aspect: wgpu::TextureAspect::All,
                },
                wgpu::TexelCopyTextureInfo {
                    texture: &self.destination,
                    mip_level: 0,
                    origin: wgpu::Origin3d { x: dx, y: dy, z: 0 },
                    aspect: wgpu::TextureAspect::All,
                },
                wgpu::Extent3d {
                    width,
                    height,
                    depth_or_array_layers: 1,
                },
            );
        }
    }
}

/// `GpuWork`, taken by the first renderer to draw it
pub struct Pending(std::sync::Mutex<Option<Box<dyn GpuWork>>>);
impl Pending {
    /// A renderer took it (to submit it)
    pub fn taken(&self) -> bool {
        self.0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .is_none()
    }

    pub fn take(&self) -> Option<Box<dyn GpuWork>> {
        self.0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take()
    }
}
impl std::fmt::Debug for Pending {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Pending")
    }
}
/// The same copy
impl PartialEq for Pending {
    fn eq(&self, other: &Self) -> bool {
        std::ptr::eq(self, other)
    }
}
impl From<TextureView> for TextureElement {
    fn from(view: TextureView) -> Self {
        Self {
            view,
            opaque: false,
            mipmaps: None,
            pending: None,
        }
    }
}

/// On their own, a UI Primitive fills up the whole space
#[derive(Debug, Clone)]
pub enum UIPrimitiveElement {
    RoundRect(RoundRect),
    /// And how much it is scaled (`UIElement::Scaled`)
    Text(Vec<(String, glyphon::AttrsOwned)>, f32),
    CharGrid(CharGrid),
    /// Just general holder
    Texture(TextureElement),
    Image(Image),
}

#[derive(Debug, Clone)]
pub struct PrimitiveScene {
    pub elements: Vec<(UIPrimitiveElement, DisplayAreaPx, Option<Clip>)>,
    pub cursors: CursorAreas,
    /// Where each subsurface was laid out, so whoever provides them knows
    pub subsurface_areas: Vec<(u64, DisplayAreaPx)>,
    /// How big the software cursor is drawn (eg magnified); 1: its own size
    pub cursor_scale: f32,
}
impl PrimitiveScene {
    pub fn new_empty() -> Self {
        Self {
            elements: Vec::new(),
            cursors: CursorAreas::default(),
            subsurface_areas: Vec::new(),
            cursor_scale: 1.0,
        }
    }

    pub fn add_primitive(
        &mut self,
        primitive_element: UIPrimitiveElement,
        container_area: DisplayArea,
        screen_size: DisplayContainerSize,
    ) {
        self.elements.push((
            primitive_element,
            container_area.map_onto_px_size(screen_size),
            None,
        ));
    }

    /* TODO: replace with taffy layout pass (old DisplayArea-based conversion kept for reference)
    fn add_ui_element(
        &mut self,
        element: UIElement,
        container_area: DisplayArea,
        screen_size: DisplayContainerSize,
        subsurfaces: &impl Fn(u64) -> UIElement,
    ) {
        match element {
            UIElement::Container(children) => {
                for child_element in children {
                    // draw the inner widget
                    self.add_ui_element(child_element, container_area, screen_size, subsurfaces);
                }
            }
            UIElement::Contained(inner_element, area) => {
                self.add_ui_element(
                    *inner_element,
                    area.map_onto(container_area),
                    screen_size,
                    subsurfaces,
                );
            }
            // FIXME: there are weird border lines
            UIElement::Bordered(inner_element, border_color) => {
                self.add_primitive(
                    UIPrimitiveElement::RoundRect(RoundRect {
                        corner_radius: 1.0,
                        border_width: 1.0,
                        main_color: Color::TRANSPARENT.to_rgba_f32_array(),
                        border_color: border_color.to_rgba_f32_array(),
                    }),
                    container_area,
                    screen_size,
                );

                let inner_area = DisplayArea(
                    DisplayCoord::new(1.into(), 1.into()),
                    DisplayCoord::new(
                        DisplayUnits::from_mixed(-1, 1.0),
                        DisplayUnits::from_mixed(-1, 1.0),
                    ),
                )
                .map_onto(container_area);

                // dbg!(&container_area);
                // dbg!(&container_area.size());
                // dbg!(&inner_area);

                // draw the inner widget
                self.add_ui_element(*inner_element, inner_area, screen_size, subsurfaces);
            }
            UIElement::Backgrounded(inner_element, bg_color) => {
                // clear the inside of the border
                // ^^^ no idea what I meant by this, just keeping it
                self.add_primitive(
                    UIPrimitiveElement::RoundRect(RoundRect {
                        corner_radius: 0.0,
                        border_width: 0.0,
                        main_color: bg_color.to_rgba_f32_array(),
                        // shouldn't matter
                        border_color: [0.; 4],
                    }),
                    container_area,
                    screen_size,
                );

                // draw the inner widget
                self.add_ui_element(*inner_element, container_area, screen_size, subsurfaces);
            }
            UIElement::Text(text) => {
                self.add_primitive(UIPrimitiveElement::Text(text), container_area, screen_size);
            }
            UIElement::CharGrid(char_grid) => {
                self.add_primitive(
                    UIPrimitiveElement::CharGrid(char_grid),
                    container_area,
                    screen_size,
                );
            }
            UIElement::Texture(texture_view) => {
                self.add_primitive(
                    UIPrimitiveElement::Texture(texture_view),
                    container_area,
                    screen_size,
                );
            }
            UIElement::Subsurface(surface_id) => {
                self.add_ui_element(
                    subsurfaces(surface_id),
                    container_area,
                    screen_size,
                    subsurfaces,
                );
            }
            UIElement::Nothing => {}
        }
    }
    */

    /// Adds `ui_tree` into `taffy` with each node's `UIElement` and cursor as its context.
    /// A subsurface node gets an empty child standing in for its content (`SceneLayout::fill`), put in `holes`.
    fn build_taffy_tree(
        taffy: &mut taffy::TaffyTree<NodeContext>,
        ui_tree: &UITree,
        holes: &mut HashMap<taffy::NodeId, u64>,
    ) -> taffy::NodeId {
        let UITree {
            node,
            style,
            cursor,
            children,
        } = ui_tree;

        let mut child_ids: Vec<_> = children
            .iter()
            .map(|child| Self::build_taffy_tree(taffy, child, holes))
            .collect();
        if let &UIElement::Subsurface(surface_id) = node {
            // laid out like a client's content, which only has absolutely placed children
            let placeholder = UITree::new(
                UIElement::Nothing,
                vec![UITree::leaf_styled(
                    UIElement::Nothing,
                    Style::absolute([0.0; 2], [0.0; 2]),
                )],
            );
            let id = Self::build_taffy_tree(taffy, &placeholder, holes);
            holes.insert(id, surface_id);
            child_ids.push(id);
        }
        let (node, cursor) = (node.clone(), cursor.clone());

        let node_id = taffy.new_with_children(style.into(), &child_ids).unwrap();
        taffy
            .set_node_context(node_id, Some((node, cursor)))
            .unwrap();
        node_id
    }

    /// Parents are added before children, so children draw on top.
    /// Primitives are cut to `clip`; a rounded border cuts its children to its inside.
    /// Laid out positions are drawn at `transform` of them (scaled by `UIElement::Scaled`).
    fn add_taffy_node(
        &mut self,
        taffy: &mut taffy::TaffyTree<NodeContext>,
        node_id: taffy::NodeId,
        parent_location: taffy::Point<f32>,
        clip: Option<Clip>,
        transform: Transform,
        holes: &mut Holes,
    ) {
        let layout = *taffy.layout(node_id).unwrap();
        let location = taffy::Point {
            x: parent_location.x + layout.location.x,
            y: parent_location.y + layout.location.y,
        };
        let origin = Origin {
            location,
            clip,
            transform,
        };
        if holes.take(node_id, self, layout.size, origin) {
            return;
        }
        let [left, top] = transform.apply([location.x, location.y]);
        let area = DisplayAreaPx::from_f32(
            left,
            top,
            left + layout.size.width * transform.scale,
            top + layout.size.height * transform.scale,
        );

        let (element, cursor) = std::mem::replace(
            taffy.get_node_context_mut(node_id).unwrap(),
            (UIElement::Nothing, None),
        );
        if let Some(cursor) = cursor {
            self.cursors.0.push((cursor, area));
        }
        let element_scale = match element {
            UIElement::Scaled(scale) => Some(scale),
            _ => None,
        };
        let primitive = match element {
            UIElement::Bordered { color, radius } => {
                // REVIEW: assumes the same border width on every side
                let width = layout.border.left * transform.scale;
                Some(UIPrimitiveElement::RoundRect(RoundRect {
                    corner_radius: radius * transform.scale,
                    border_width: width,
                    main_color: Color::TRANSPARENT.to_rgba_f32_array(),
                    border_color: color.to_rgba_f32_array(),
                }))
            }
            UIElement::Backgrounded(bg_color) => Some(UIPrimitiveElement::RoundRect(RoundRect {
                corner_radius: 0.0,
                border_width: 0.0,
                main_color: bg_color.to_rgba_f32_array(),
                // shouldn't matter
                border_color: [0.; 4],
            })),
            UIElement::Text(text) => Some(UIPrimitiveElement::Text(text, transform.scale)),
            UIElement::CharGrid(char_grid) => Some(UIPrimitiveElement::CharGrid(char_grid)),
            UIElement::Texture(texture_view) => Some(UIPrimitiveElement::Texture(texture_view)),
            UIElement::Image(image) => Some(UIPrimitiveElement::Image(image)),
            // already resolved into a child in `build_taffy_tree`
            UIElement::Subsurface(surface_id) => {
                self.subsurface_areas.push((surface_id, area));
                None
            }
            UIElement::Scaled(_) | UIElement::Nothing => None,
        };
        let child_transform = match element_scale {
            // scaled around its own top-left, which stays where it is drawn
            Some(scale) => {
                let scale = transform.scale * scale;
                Transform {
                    scale,
                    offset: [left - location.x * scale, top - location.y * scale],
                }
            }
            None => transform,
        };
        let style = taffy.style(node_id).unwrap();
        // a node with an explicit size is a box: its children can't draw outside it
        let is_box = !style.size.width.is_auto() && !style.size.height.is_auto();
        let child_clip = Self::child_clip(primitive.as_ref(), area, clip, is_box);
        if let Some(primitive) = primitive {
            self.elements.push((primitive, area, clip));
        }

        for child_id in taffy.children(node_id).unwrap() {
            self.add_taffy_node(
                taffy,
                child_id,
                location,
                child_clip,
                child_transform,
                holes,
            );
        }
    }

    /// The clip of a node's children: cut to its rounded inside, or to it if it's a box
    fn child_clip(
        primitive: Option<&UIPrimitiveElement>,
        area: DisplayAreaPx,
        clip: Option<Clip>,
        is_box: bool,
    ) -> Option<Clip> {
        match primitive {
            Some(UIPrimitiveElement::RoundRect(rect)) if rect.corner_radius > 0.0 => {
                let width = rect.border_width.to_px().cast_signed();
                let DisplayAreaPx([[left, top], [right, bot]]) = area;
                let inside =
                    DisplayAreaPx::new(left + width, top + width, right - width, bot - width);
                Some(Clip {
                    area: clip.map_or(inside, |clip| clip.area.intersection(inside)),
                    rounded: inside,
                    radius: (rect.corner_radius - rect.border_width).max(0.0),
                })
            }
            _ if is_box => Some(match clip {
                Some(clip) => Clip {
                    area: clip.area.intersection(area),
                    ..clip
                },
                None => Clip {
                    area,
                    rounded: area,
                    radius: 0.0,
                },
            }),
            _ => clip,
        }
    }

    pub fn from_ui_tree(
        content: &UITree,
        screen_size: DisplayContainerSize,
        subsurfaces: impl Fn(u64) -> UITree,
    ) -> Self {
        SceneLayout::new(content, screen_size).fill(subsurfaces)
    }

    /// Lays out the tree at `root` in `width` x `height`, and adds it from `origin`
    fn lay_out(
        &mut self,
        taffy: &mut taffy::TaffyTree<NodeContext>,
        root: taffy::NodeId,
        [width, height]: [f32; 2],
        origin: Origin,
        holes: &mut Holes,
    ) {
        taffy
            .compute_layout_with_measure(
                root,
                taffy::Size {
                    width: taffy::AvailableSpace::Definite(width),
                    height: taffy::AvailableSpace::Definite(height),
                },
                |inputs, _node_id, _element, style| {
                    // leaves with auto size take all the space they can
                    taffy::compute_leaf_layout(
                        inputs,
                        style,
                        |_, _| 0.0,
                        |known_dimensions, available_space| {
                            let fill = |space| match space {
                                taffy::AvailableSpace::Definite(space) => space,
                                _ => 0.0,
                            };
                            taffy::Size {
                                width: known_dimensions
                                    .width
                                    .unwrap_or_else(|| fill(available_space.width)),
                                height: known_dimensions
                                    .height
                                    .unwrap_or_else(|| fill(available_space.height)),
                            }
                        },
                    )
                },
            )
            .unwrap();
        let Origin {
            location,
            clip,
            transform,
        } = origin;
        self.add_taffy_node(taffy, root, location, clip, transform, holes);
    }
}

/// A laid out `UITree` with its subsurfaces' content left out: filled in each frame (`fill`), so a client's new
/// buffer doesn't lay out the rest again
#[derive(Debug, Clone)]
pub struct SceneLayout {
    scene: PrimitiveScene,
    /// In drawing order
    holes: Vec<Hole>,
}
/// Where a laid out node's children are drawn from
#[derive(Debug, Clone, Copy)]
struct Origin {
    location: taffy::Point<f32>,
    clip: Option<Clip>,
    transform: Transform,
}
/// Where a subsurface's content goes
#[derive(Debug, Clone)]
struct Hole {
    surface_id: u64,
    /// Its content is drawn before `scene.elements[element]`, and its cursors go before `scene.cursors.0[cursor]`
    element: usize,
    cursor: usize,
    size: taffy::Size<f32>,
    origin: Origin,
}
/// The nodes standing in for subsurfaces' content (`build_taffy_tree`), and those laid out
#[derive(Default)]
struct Holes {
    ids: HashMap<taffy::NodeId, u64>,
    found: Vec<Hole>,
}
impl Holes {
    /// Records `node_id`, laid out in `scene` at `origin`, if it stands in for a subsurface's content
    fn take(
        &mut self,
        node_id: taffy::NodeId,
        scene: &PrimitiveScene,
        size: taffy::Size<f32>,
        origin: Origin,
    ) -> bool {
        let Some(surface_id) = self.ids.remove(&node_id) else {
            return false;
        };
        self.found.push(Hole {
            surface_id,
            element: scene.elements.len(),
            cursor: scene.cursors.0.len(),
            size,
            origin,
        });
        true
    }
}
impl SceneLayout {
    #[must_use]
    pub fn new(content: &UITree, screen_size: DisplayContainerSize) -> Self {
        let mut taffy = taffy::TaffyTree::new();
        let mut holes = Holes::default();
        let root = PrimitiveScene::build_taffy_tree(&mut taffy, content, &mut holes.ids);
        let mut scene = PrimitiveScene::new_empty();
        scene.lay_out(
            &mut taffy,
            root,
            [screen_size.width as f32, screen_size.height as f32],
            Origin {
                location: taffy::Point { x: 0.0, y: 0.0 },
                clip: None,
                transform: Transform::IDENTITY,
            },
            &mut holes,
        );
        Self {
            scene,
            holes: holes.found,
        }
    }

    /// The scene, with each subsurface's content from `subsurfaces` (laid out in its place)
    #[must_use]
    pub fn fill(&self, subsurfaces: impl Fn(u64) -> UITree) -> PrimitiveScene {
        let mut scene = PrimitiveScene {
            elements: Vec::with_capacity(self.scene.elements.len()),
            cursors: CursorAreas::default(),
            subsurface_areas: self.scene.subsurface_areas.clone(),
            cursor_scale: self.scene.cursor_scale,
        };
        let (mut element, mut cursor) = (0, 0);
        for hole in &self.holes {
            scene
                .elements
                .extend_from_slice(&self.scene.elements[element..hole.element]);
            scene
                .cursors
                .0
                .extend_from_slice(&self.scene.cursors.0[cursor..hole.cursor]);
            (element, cursor) = (hole.element, hole.cursor);
            let mut taffy = taffy::TaffyTree::new();
            let mut no_holes = Holes::default();
            let root = PrimitiveScene::build_taffy_tree(
                &mut taffy,
                &subsurfaces(hole.surface_id),
                &mut no_holes.ids,
            );
            scene.lay_out(
                &mut taffy,
                root,
                [hole.size.width, hole.size.height],
                hole.origin,
                &mut no_holes,
            );
        }
        scene
            .elements
            .extend_from_slice(&self.scene.elements[element..]);
        scene
            .cursors
            .0
            .extend_from_slice(&self.scene.cursors.0[cursor..]);
        scene
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum UIElement {
    /// With `radius > 0`, children are cut to the rounded inside
    Bordered {
        color: Color,
        radius: f32,
    },
    /// TODO: better name
    Backgrounded(Color),

    Text(Vec<(String, glyphon::AttrsOwned)>),

    /// should display like a terminal
    ///
    /// most important feature is that each character is the same size
    CharGrid(CharGrid),

    /// TODO: replace image with this
    Texture(TextureElement),

    /// Pixels from an applet, which has no GPU device to make a `Texture`; stretched over the node
    Image(Image),

    /// Reference to an embedded UI element
    Subsurface(u64),

    /// Draws its children this many times as big, from its top-left (eg a preview of an applet at 0.2).
    /// They are laid out as usual, so give them their full size, and it the scaled size.
    Scaled(f32),

    Nothing,
}

/// The pointer's look while it is over a node
#[derive(Debug, Clone, PartialEq)]
pub enum Cursor {
    Named(CursorIcon),
    Hidden,
    Custom {
        /// RGBA8, row-major
        rgba: Arc<[u8]>,
        width: u16,
        height: u16,
        /// In image px
        hotspot: [u16; 2],
        /// Image px per screen px (eg 2.0 for a scale 2 buffer on a scale 1 screen)
        scale: f32,
    },
}

#[derive(Debug, Clone, PartialEq)]
pub struct UITree {
    node: UIElement,
    style: Style,
    /// `None` uses the parent's cursor (the default cursor at the root)
    cursor: Option<Cursor>,

    children: Vec<UITree>,
}
impl UITree {
    #[must_use]
    pub fn new(node: UIElement, children: Vec<Self>) -> Self {
        Self::new_styled(node, Style::full_size(), children)
    }

    #[must_use]
    pub const fn new_styled(node: UIElement, style: Style, children: Vec<Self>) -> Self {
        Self {
            node,
            style,
            cursor: None,
            children,
        }
    }

    #[must_use]
    pub fn with_cursor(mut self, cursor: Option<Cursor>) -> Self {
        self.cursor = cursor;
        self
    }

    /// The pointing hand over it, for something clickable
    #[must_use]
    pub fn with_pointer(self) -> Self {
        self.with_cursor(Some(Cursor::Named(CursorIcon::Pointer)))
    }

    #[must_use]
    pub fn leaf(node: UIElement) -> Self {
        Self::new(node, Vec::new())
    }

    #[must_use]
    pub fn leaf_styled(node: UIElement, style: Style) -> Self {
        Self::new_styled(node, style, Vec::new())
    }

    #[must_use]
    pub fn into_children(self) -> Vec<Self> {
        self.children
    }

    pub fn add_child(&mut self, child: Self) {
        self.children.push(child);
    }

    /// Wraps self in a full-size node with a 1px border
    #[must_use]
    pub fn bordered(self, border: Color) -> Self {
        Self::new_styled(
            UIElement::border(border),
            Style {
                border: Length::uniform_rect(Length::Px(1.0)),
                ..Style::full_size()
            },
            vec![self],
        )
    }

    /// Wraps self in a full-size backgrounded node
    #[must_use]
    pub fn fill_bg(self, bg: Color) -> Self {
        Self::new(UIElement::Backgrounded(bg), vec![self])
    }

    /// No node content, just children
    pub fn new_container(children: Vec<Self>) -> Self {
        Self::new(UIElement::Nothing, children)
    }

    /// No node content, just children
    pub fn new_container_styled(style: Style, children: Vec<Self>) -> Self {
        Self::new_styled(UIElement::Nothing, style, children)
    }

    /// Takes in a list of full-size elements and returns a combined ui element where they are equally spaced
    /// across the horizontal axis and take full height.
    /// TODO: take in horizontal vs vertical as input or make this into two functions
    pub fn combine_displays(subdisplays: Vec<Self>) -> Self {
        Self::new_container_styled(
            Style {
                display: Display::Grid,
                // one equal column per subdisplay, one full-height row
                grid_template_columns: vec![TrackSize::Fr(1.0); subdisplays.len()],
                grid_template_rows: vec![TrackSize::Fr(1.0)],
                ..Style::full_size()
            },
            subdisplays,
        )
    }
}
impl From<UIElement> for UITree {
    fn from(node: UIElement) -> Self {
        Self::leaf(node)
    }
}
impl From<String> for UITree {
    fn from(raw_content: String) -> Self {
        Self::leaf(raw_content.into())
    }
}

impl UIElement {
    /// A square-cornered border
    #[must_use]
    pub const fn border(color: Color) -> Self {
        Self::Bordered { color, radius: 0.0 }
    }

    /// For background, you must draw a rectangle
    #[must_use]
    pub fn glyphon_attr(fg: Color) -> glyphon::AttrsOwned {
        glyphon::AttrsOwned::new(
            &glyphon::Attrs::new()
                .family(glyphon::Family::Monospace)
                .color(fg.into()),
        )
    }

    #[must_use]
    pub const fn inner_size_of_bordered(
        container_size: DisplayContainerSize,
    ) -> DisplayContainerSize {
        DisplayContainerSize {
            // TODO: figure out all the edge cases like this
            width: container_size.width.saturating_sub(2),
            height: container_size.height.saturating_sub(2),
        }
    }

    pub fn as_tree(self) -> UITree {
        self.into()
    }

    /// Taffy equivalent of the old `Contained(DisplayArea)`:
    /// absolutely positioned, with each side's distance from the matching side of the parent.
    /// Size is determined by the insets.
    ///
    /// Ex: area `[[0.2, 0.0], [1.0, 1.0]]` is
    /// `left: Percent(0.2), right: Percent(0.0), top: Percent(0.0), bottom: Percent(0.0)`.
    #[must_use]
    pub fn contained(self, inset: taffy::Rect<LengthAuto>) -> UITree {
        UITree::leaf_styled(
            self,
            Style {
                position: taffy::Position::Absolute,
                inset,
                ..Default::default()
            },
        )
    }
}
impl From<Option<Self>> for UIElement {
    fn from(value: Option<Self>) -> Self {
        value.unwrap_or(Self::Nothing)
    }
}
impl From<String> for UIElement {
    fn from(raw_content: String) -> Self {
        Self::Text(vec![(raw_content, Self::glyphon_attr(Color::WHITE))])
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A client's content, like a wl surface's: absolutely placed children
    fn client() -> UITree {
        UITree::new(
            UIElement::Nothing,
            vec![
                UITree::leaf_styled(
                    UIElement::Backgrounded(Color::RED),
                    Style::absolute([3.0, 4.0], [50.0, 20.0]),
                ),
                UITree::leaf_styled(
                    UIElement::Backgrounded(Color::WHITE),
                    Style::absolute([-5.0, 10.0], [500.0, 30.0]),
                ),
            ],
        )
        .with_cursor(Some(Cursor::Hidden))
    }

    /// `client` between siblings, scaled and cut by a rounded border
    fn tree(client: UITree) -> UITree {
        UITree::new_styled(
            UIElement::Scaled(0.5),
            Style::absolute([10.0, 20.0], [800.0, 600.0]),
            vec![UITree::new(
                UIElement::Bordered {
                    color: Color::RED,
                    radius: 8.0,
                },
                vec![
                    UITree::leaf(UIElement::Backgrounded(Color::WHITE)),
                    client,
                    UITree::from("after".to_string()),
                ],
            )],
        )
    }

    #[test]
    fn filled_subsurfaces_are_laid_out_like_inline_content() {
        let size = DisplayContainerSize::new(1920, 1080);
        let filled =
            SceneLayout::new(&tree(UITree::leaf(UIElement::Subsurface(7))), size).fill(|id| {
                assert_eq!(id, 7);
                client()
            });
        let inline = SceneLayout::new(&tree(UITree::new(UIElement::Nothing, vec![client()])), size)
            .fill(|_| unreachable!("no subsurfaces"));
        assert_eq!(
            format!("{:?}", filled.elements),
            format!("{:?}", inline.elements)
        );
        assert_eq!(
            format!("{:?}", filled.cursors.0),
            format!("{:?}", inline.cursors.0)
        );
        assert_eq!(filled.subsurface_areas.len(), 1);
    }
}
