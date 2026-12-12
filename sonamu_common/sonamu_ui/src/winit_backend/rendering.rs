//! Since this is a private module, I can just make all the structs and fields pub as needed

use super::text::TextRenderer;
use super::{CapturedFrame, UIDisplay};
use crate::profile::{self, GpuTimer, Profile};
use crate::{
    display_units::DisplayAreaPx,
    ui_element::{Clip, Image, PrimitiveScene, RoundRect, SceneElement, UIPrimitiveElement},
    winit_backend::WgpuData,
};
use std::{collections::HashMap, iter, ops::Range, sync::mpsc};
use wgpu::{
    BindGroupLayout, Device, MultisampleState, PipelineCompilationOptions, RenderPipeline,
    SurfaceConfiguration, TextureView, include_wgsl,
};

#[repr(C)]
#[derive(Copy, Clone, Debug, bytemuck::Pod, bytemuck::Zeroable)]
pub(super) struct Vertex {
    position: [f32; 3],
}
impl Vertex {
    const ATTRIBS: [wgpu::VertexAttribute; 1] = wgpu::vertex_attr_array![0 => Float32x3];

    /// Large triangle trick to cover the whole screen (images, cut by a scissor)
    /// https://webgpufundamentals.org/webgpu/lessons/webgpu-large-triangle-to-cover-clip-space.html (allegedly 5%)
    pub(super) const VERTICES: &[Self] = &[
        // A
        Self {
            position: [3., -1., 0.0],
        },
        // B
        Self {
            position: [-1., 3., 0.0],
        },
        // C
        Self {
            position: [-1., -1., 0.0],
        },
    ];

    pub(super) const fn desc() -> wgpu::VertexBufferLayout<'static> {
        wgpu::VertexBufferLayout {
            array_stride: size_of::<Self>() as wgpu::BufferAddress,
            step_mode: wgpu::VertexStepMode::Vertex,
            attributes: &Self::ATTRIBS,
        }
    }
}

/// A `Clip`'s rounded rect as instance data, for the shaders' `coverage`
/// (`Clip::area` is cut by the scissor rect in `draw_primitive_scene`)
#[repr(C)]
#[derive(Copy, Clone, bytemuck::Pod, bytemuck::Zeroable, Debug)]
pub(super) struct ClipInstance {
    origin: [f32; 2],
    size: [f32; 2],
    radius: f32,
}
impl ClipInstance {
    /// `origin`: the surface's top left in scene px (see `DrawingSharedData::origin`)
    pub(super) fn new(clip: Option<Clip>, [x, y]: [f32; 2]) -> Self {
        match clip {
            Some(Clip {
                rounded: area,
                radius,
                ..
            }) => Self {
                origin: [area.0[0][0] as f32 - x, area.0[0][1] as f32 - y],
                size: [area.size().width as f32, area.size().height as f32],
                radius,
            },
            // covers any screen
            None => Self {
                origin: [-1e6, -1e6],
                size: [2e6, 2e6],
                radius: 0.0,
            },
        }
    }
}

/// The largest instance a pipeline takes
const MAX_INSTANCE_SIZE: usize = {
    let sizes = [size_of::<RoundRectInstance>(), size_of::<ImageInstance>()];
    let mut max = 0;
    let mut index = 0;
    while index < sizes.len() {
        if sizes[index] > max {
            max = sizes[index];
        }
        index += 1;
    }
    max
};

/// A frame's instance data, in one vertex buffer written once before it is submitted
/// (a buffer per element was a large part of each frame)
#[derive(Default)]
pub(super) struct Instances {
    buffer: Option<wgpu::Buffer>,
    bytes: Vec<u8>,
}
impl Instances {
    /// Empties it, with room for `count` instances
    fn prepare(&mut self, device: &Device, count: usize) {
        self.bytes.clear();
        let size = (count.max(1) * MAX_INSTANCE_SIZE).next_power_of_two() as u64;
        if self
            .buffer
            .as_ref()
            .is_none_or(|buffer| buffer.size() < size)
        {
            self.buffer = Some(device.create_buffer(&wgpu::BufferDescriptor {
                label: Some("Instance Buffer"),
                size,
                usage: wgpu::BufferUsages::VERTEX | wgpu::BufferUsages::COPY_DST,
                mapped_at_creation: false,
            }));
        }
    }

    /// Adds `instance` and binds it to vertex slot 1 (the instance slot)
    fn bind<T: bytemuck::Pod>(&mut self, render_pass: &mut wgpu::RenderPass, instance: T) {
        let start = self.push(instance);
        render_pass.set_vertex_buffer(1, self.slice(start..self.bytes.len() as u64));
    }

    /// Adds `instance`, returning where it starts (bytes)
    fn push<T: bytemuck::Pod>(&mut self, instance: T) -> u64 {
        let start = self.bytes.len() as u64;
        self.bytes.extend_from_slice(bytemuck::bytes_of(&instance));
        start
    }

    fn slice(&self, bytes: Range<u64>) -> wgpu::BufferSlice<'_> {
        self.buffer
            .as_ref()
            .expect("prepared before drawing")
            .slice(bytes)
    }

    /// Writes the instances; before submitting the frame
    fn upload(&self, queue: &wgpu::Queue) {
        if let Some(buffer) = &self.buffer
            && !self.bytes.is_empty()
        {
            queue.write_buffer(buffer, 0, &self.bytes);
        }
    }
}

#[repr(C)]
#[derive(Copy, Clone, bytemuck::Pod, bytemuck::Zeroable, Debug)]
pub(super) struct RoundRectInstance {
    /// This is the top left, not the center
    /// Currently includes the border
    origin: [f32; 2],
    /// Currently includes the border
    size: [f32; 2],
    corner_radius: f32,
    border_dist: f32,
    main_color: [f32; 4],
    border_color: [f32; 4],
    clip: ClipInstance,
    /// Left, top, right, bottom (surface px): what of it shows (its quad is cut to it, instead of a scissor)
    bounds: [f32; 4],
}
impl RoundRectInstance {
    const ATTRIBS: [wgpu::VertexAttribute; 10] = wgpu::vertex_attr_array![
        1 => Float32x2,
        2 => Float32x2,
        3 => Float32,
        4 => Float32,
        5 => Float32x4,
        6 => Float32x4,
        7 => Float32x2,
        8 => Float32x2,
        9 => Float32,
        10 => Float32x4,
    ];

    pub(super) const fn desc() -> wgpu::VertexBufferLayout<'static> {
        wgpu::VertexBufferLayout {
            array_stride: size_of::<Self>() as wgpu::BufferAddress,
            step_mode: wgpu::VertexStepMode::Instance,
            attributes: &Self::ATTRIBS,
        }
    }
}

/// Rounded rects, batched: one instanced draw of quads for consecutive ones
pub struct RectangleRenderer {
    render_pipeline: RenderPipeline,
    /// The surface's size, for the vertex shader
    surface: wgpu::Buffer,
    bind_group: wgpu::BindGroup,
}
impl RectangleRenderer {
    pub fn new(device: &Device, surface_config: &SurfaceConfiguration) -> Self {
        let layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("rect_bind_group_layout"),
            entries: &[wgpu::BindGroupLayoutEntry {
                binding: 0,
                visibility: wgpu::ShaderStages::VERTEX,
                ty: wgpu::BindingType::Buffer {
                    ty: wgpu::BufferBindingType::Uniform,
                    has_dynamic_offset: false,
                    min_binding_size: None,
                },
                count: None,
            }],
        });
        let surface = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("rect_surface_size"),
            size: 16,
            usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        let bind_group = device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("rect_bind_group"),
            layout: &layout,
            entries: &[wgpu::BindGroupEntry {
                binding: 0,
                resource: surface.as_entire_binding(),
            }],
        });
        let rectangle_render_pipeline_layout =
            device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
                label: Some("Render Pipeline Layout"),
                bind_group_layouts: &[Some(&layout)],
                immediate_size: 0,
            });
        let rectangle_shader = device.create_shader_module(include_wgsl!("rectangle_shader.wgsl"));
        let render_pipeline = device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
            label: Some("Rectangle Render Pipeline"),
            layout: Some(&rectangle_render_pipeline_layout),
            vertex: wgpu::VertexState {
                module: &rectangle_shader,
                entry_point: Some("vs_main"),
                buffers: &[RoundRectInstance::desc()],
                compilation_options: PipelineCompilationOptions::default(),
            },
            fragment: Some(wgpu::FragmentState {
                module: &rectangle_shader,
                entry_point: Some("fs_main"),
                targets: &[Some(wgpu::ColorTargetState {
                    format: surface_config.format,
                    blend: Some(wgpu::BlendState {
                        color: wgpu::BlendComponent::OVER,
                        alpha: wgpu::BlendComponent::OVER,
                    }),
                    write_mask: wgpu::ColorWrites::ALL,
                })],
                compilation_options: PipelineCompilationOptions::default(),
            }),
            primitive: wgpu::PrimitiveState {
                topology: wgpu::PrimitiveTopology::TriangleList,
                strip_index_format: None,
                front_face: wgpu::FrontFace::Ccw,
                cull_mode: None,
                // Setting this to anything other than Fill requires Features::POLYGON_MODE_LINE
                // or Features::POLYGON_MODE_POINT
                polygon_mode: wgpu::PolygonMode::Fill,
                // Requires Features::DEPTH_CLIP_CONTROL
                unclipped_depth: false,
                // Requires Features::CONSERVATIVE_RASTERIZATION
                conservative: false,
            },
            depth_stencil: None,
            multisample: MultisampleState {
                count: 1,
                mask: !0,
                alpha_to_coverage_enabled: false,
            },
            // If the pipeline will be used with a multiview render pass, this
            // tells wgpu to render to just specific texture layers.
            multiview_mask: None,
            // Useful for optimizing shader compilation on Android
            cache: None,
        });

        Self {
            render_pipeline,
            surface,
            bind_group,
        }
    }

    /// Before the frame's pass: the surface it draws on is `size`
    fn prepare(&self, queue: &wgpu::Queue, [width, height]: [u32; 2]) {
        queue.write_buffer(
            &self.surface,
            0,
            bytemuck::cast_slice(&[width as f32, height as f32, 0.0, 0.0]),
        );
    }
}

#[repr(C)]
#[derive(Copy, Clone, bytemuck::Pod, bytemuck::Zeroable, Debug)]
pub(super) struct ImageInstance {
    /// This is the top left, not the center
    /// Currently includes the border
    origin: [f32; 2],
    /// Currently includes the border
    size: [f32; 2],
    clip: ClipInstance,
    /// 1: ignore the texture's alpha (`TextureElement::opaque`)
    opaque: f32,
}
impl ImageInstance {
    const ATTRIBS: [wgpu::VertexAttribute; 6] = wgpu::vertex_attr_array![
        1 => Float32x2,
        2 => Float32x2,
        3 => Float32x2,
        4 => Float32x2,
        5 => Float32,
        6 => Float32,
    ];

    pub(super) const fn desc() -> wgpu::VertexBufferLayout<'static> {
        wgpu::VertexBufferLayout {
            array_stride: size_of::<Self>() as wgpu::BufferAddress,
            step_mode: wgpu::VertexStepMode::Instance,
            attributes: &Self::ATTRIBS,
        }
    }

    fn set_instance_buffer(
        drawing_shared_data: &mut DrawingSharedData,
        area: DisplayAreaPx,
        clip: Option<Clip>,
        opaque: bool,
    ) {
        let instance = Self {
            origin: drawing_shared_data.shift(area),
            size: [area.size().width as f32, area.size().height as f32],
            clip: ClipInstance::new(clip, drawing_shared_data.origin),
            opaque: f32::from(u8::from(opaque)),
        };
        drawing_shared_data
            .instances
            .bind(&mut drawing_shared_data.render_pass, instance);
    }
}

pub struct ImageRenderer {
    render_pipeline: RenderPipeline,
    image_texture_bind_group_layout: BindGroupLayout,
    sampler: wgpu::Sampler,
}
impl ImageRenderer {
    pub fn new(device: &Device, surface_config: &SurfaceConfiguration) -> Self {
        let image_texture_bind_group_layout =
            device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
                entries: &[
                    wgpu::BindGroupLayoutEntry {
                        binding: 0,
                        visibility: wgpu::ShaderStages::FRAGMENT,
                        ty: wgpu::BindingType::Texture {
                            multisampled: false,
                            view_dimension: wgpu::TextureViewDimension::D2,
                            sample_type: wgpu::TextureSampleType::Float { filterable: true },
                        },
                        count: None,
                    },
                    wgpu::BindGroupLayoutEntry {
                        binding: 1,
                        visibility: wgpu::ShaderStages::FRAGMENT,
                        ty: wgpu::BindingType::Sampler(wgpu::SamplerBindingType::Filtering),
                        count: None,
                    },
                ],
                label: Some("image_texture_bind_group_layout"),
            });
        let image_render_pipeline_layout =
            device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
                label: Some("Render Pipeline Layout"),
                bind_group_layouts: &[
                    // Difference
                    Some(&image_texture_bind_group_layout),
                ],
                immediate_size: 0,
            });
        let image_shader = device.create_shader_module(include_wgsl!("image_shader.wgsl"));
        let render_pipeline = device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
            label: Some("Image Render Pipeline"),
            layout: Some(&image_render_pipeline_layout),
            vertex: wgpu::VertexState {
                module: &image_shader,
                entry_point: Some("vs_main"),
                buffers: &[Vertex::desc(), ImageInstance::desc()],
                compilation_options: PipelineCompilationOptions::default(),
            },
            fragment: Some(wgpu::FragmentState {
                module: &image_shader,
                entry_point: Some("fs_main"),
                targets: &[Some(wgpu::ColorTargetState {
                    format: surface_config.format,
                    blend: Some(wgpu::BlendState {
                        color: wgpu::BlendComponent::OVER,
                        alpha: wgpu::BlendComponent::OVER,
                    }),
                    write_mask: wgpu::ColorWrites::ALL,
                })],
                compilation_options: PipelineCompilationOptions::default(),
            }),
            primitive: wgpu::PrimitiveState {
                topology: wgpu::PrimitiveTopology::TriangleList,
                strip_index_format: None,
                front_face: wgpu::FrontFace::Ccw,
                cull_mode: Some(wgpu::Face::Back),
                // Setting this to anything other than Fill requires Features::POLYGON_MODE_LINE
                // or Features::POLYGON_MODE_POINT
                polygon_mode: wgpu::PolygonMode::Fill,
                // Requires Features::DEPTH_CLIP_CONTROL
                unclipped_depth: false,
                // Requires Features::CONSERVATIVE_RASTERIZATION
                conservative: false,
            },
            depth_stencil: None,
            multisample: MultisampleState {
                count: 1,
                mask: !0,
                alpha_to_coverage_enabled: false,
            },
            // If the pipeline will be used with a multiview render pass, this
            // tells wgpu to render to just specific texture layers.
            multiview_mask: None,
            // Useful for optimizing shader compilation on Android
            cache: None,
        });

        let sampler = device.create_sampler(&wgpu::SamplerDescriptor {
            address_mode_u: wgpu::AddressMode::ClampToEdge,
            address_mode_v: wgpu::AddressMode::ClampToEdge,
            address_mode_w: wgpu::AddressMode::ClampToEdge,
            mag_filter: wgpu::FilterMode::Linear,
            min_filter: wgpu::FilterMode::Linear,
            mipmap_filter: wgpu::MipmapFilterMode::Linear,
            // only images and surfaces made with `mipmaps::level_count` have levels
            ..Default::default()
        });

        Self {
            render_pipeline,
            image_texture_bind_group_layout,
            sampler,
        }
    }
}

/// Data needed for drawing
pub(super) struct DrawingSharedData<'a> {
    render_pass: wgpu::RenderPass<'a>,

    rectangle_renderer: &'a RectangleRenderer,
    image_renderer: &'a ImageRenderer,
    text_renderer: &'a TextRenderer,

    /// Just one large triangle
    vertex_buffer: &'a wgpu::Buffer,

    image_cache: &'a mut ImageCache,
    instances: &'a mut Instances,
    profile: &'a mut Profile,
    device: &'a Device,
    queue: &'a wgpu::Queue,
    /// The surface's top left in scene px, for showing part of a larger scene (eg one monitor of several)
    origin: [f32; 2],
    /// The image pipeline is bound in `render_pass`
    image_bound: bool,
    /// Only this is drawn (scene px; one area of a partial redraw), the rest of the surface kept
    limit: Option<DisplayAreaPx>,
}

/// Consecutive elements drawn as one instanced draw
enum Batch {
    /// Text and grids: their glyphs' instances in `TextRenderer`'s buffer
    Text(Range<u32>),
    /// Rects: their bytes in `Instances`
    Rects(Range<u64>),
}

impl WgpuData {
    /// Frees the images not drawn since the last call; call once a scene was drawn on every surface
    /// (per surface, each monitor's would go when another is drawn)
    pub(super) fn forget_undrawn(&mut self) {
        self.image_cache.forget_undrawn();
    }

    /// Keeps the images `scene` shows on `shown` as if drawn (a monitor left showing them, not drawn again)
    pub(super) fn keep_shown(&mut self, scene: &PrimitiveScene, shown: DisplayAreaPx) {
        for (element, area, clip) in &scene.elements {
            if let UIPrimitiveElement::Image(image) = element
                && visible_area(*area, *clip, shown).is_some()
                && let Some((_, drawn)) = self.image_cache.textures.get_mut(&image.id())
            {
                *drawn = true;
            }
        }
    }
}

#[derive(Default)]
pub(super) struct ImageCache {
    /// By image id: its texture (`None`: it can't be one, so isn't drawn) and whether this frame drew it
    textures: HashMap<u64, (Option<TextureView>, bool)>,
}
/// `rgba` with its colors times its alpha, as the pipelines blend (borrowed if opaque)
fn premultiplied(rgba: &[u8]) -> std::borrow::Cow<'_, [u8]> {
    if rgba
        .as_chunks::<4>()
        .0
        .iter()
        .all(|pixel| pixel[3] == u8::MAX)
    {
        return rgba.into();
    }
    let mut rgba = rgba.to_vec();
    for pixel in rgba.as_chunks_mut::<4>().0 {
        let alpha = u16::from(pixel[3]);
        for channel in &mut pixel[..3] {
            *channel = (u16::from(*channel) * alpha / 255) as u8;
        }
    }
    rgba.into()
}

/// `image` as a texture with mipmaps; `None` if it is empty or larger than the GPU's textures can be
fn upload(device: &Device, queue: &wgpu::Queue, image: &Image) -> Option<TextureView> {
    let [width, height] = image.size();
    let max = device.limits().max_texture_dimension_2d;
    if width == 0 || height == 0 {
        return None;
    }
    if width > max || height > max {
        log::warn!("A {width}x{height} image isn't drawn: the GPU takes up to {max} px a side");
        return None;
    }
    let size = wgpu::Extent3d {
        width,
        height,
        depth_or_array_layers: 1,
    };
    let texture = device.create_texture(&wgpu::TextureDescriptor {
        size,
        mip_level_count: crate::mipmaps::level_count(size),
        sample_count: 1,
        dimension: wgpu::TextureDimension::D2,
        format: wgpu::TextureFormat::Rgba8UnormSrgb,
        usage: wgpu::TextureUsages::TEXTURE_BINDING
            | wgpu::TextureUsages::COPY_DST
            | crate::mipmaps::USAGE,
        label: Some("image_texture"),
        view_formats: &[],
    });
    queue.write_texture(
        texture.as_image_copy(),
        &premultiplied(image.rgba()),
        wgpu::TexelCopyBufferLayout {
            offset: 0,
            bytes_per_row: Some(4 * width),
            rows_per_image: Some(height),
        },
        size,
    );
    crate::mipmaps::generate(device, queue, &texture);
    Some(texture.create_view(&wgpu::TextureViewDescriptor::default()))
}

impl ImageCache {
    /// The image's texture, uploaded the first time (an image that can't be one is tried once, not every frame)
    fn get(&mut self, device: &Device, queue: &wgpu::Queue, image: &Image) -> Option<&TextureView> {
        let (view, drawn) = self
            .textures
            .entry(image.id())
            .or_insert_with(|| (upload(device, queue, image), false));
        *drawn = true;
        view.as_ref()
    }

    fn forget_undrawn(&mut self) {
        self.textures.retain(|_, (_, drawn)| std::mem::take(drawn));
    }
}

impl DrawingSharedData<'_> {
    /// The area's top left on the surface
    fn shift(&self, area: DisplayAreaPx) -> [f32; 2] {
        [
            area.0[0][0] as f32 - self.origin[0],
            area.0[0][1] as f32 - self.origin[1],
        ]
    }

    /// Binds the image pipeline and the large triangle, unless bound already (each bind costs the driver a state flush)
    fn bind_image_pipeline(&mut self) {
        if self.image_bound {
            return;
        }
        self.image_bound = true;
        self.render_pass
            .set_pipeline(&self.image_renderer.render_pipeline);
        self.render_pass
            .set_vertex_buffer(0, self.vertex_buffer.slice(..));
    }

    /// Adds the rect's instance, cut to `visible`, returning its bytes in `instances`
    fn push_rect(
        &mut self,
        round_rect: &RoundRect,
        display_area_px: DisplayAreaPx,
        clip: Option<Clip>,
        visible: DisplayAreaPx,
    ) -> Range<u64> {
        let [left, top] = self.shift(visible);
        let size = visible.size();
        let instance = RoundRectInstance {
            // this currently takes in top left
            origin: self.shift(display_area_px),
            size: [
                display_area_px.size().width as f32,
                display_area_px.size().height as f32,
            ],
            corner_radius: round_rect.corner_radius,
            border_dist: round_rect.border_width,
            main_color: round_rect.main_color,
            border_color: round_rect.border_color,
            clip: ClipInstance::new(clip, self.origin),
            bounds: [
                left,
                top,
                left + size.width as f32,
                top + size.height as f32,
            ],
        };
        let start = self.instances.push(instance);
        start..start + size_of::<RoundRectInstance>() as u64
    }

    fn draw_texture(
        &mut self,
        texture_view: &TextureView,
        display_area_px: DisplayAreaPx,
        clip: Option<Clip>,
        opaque: bool,
    ) {
        self.bind_image_pipeline();

        // set bind group (which holds the image texture)
        {
            let diffuse_bind_group = self.device.create_bind_group(&wgpu::BindGroupDescriptor {
                layout: &self.image_renderer.image_texture_bind_group_layout,
                entries: &[
                    wgpu::BindGroupEntry {
                        binding: 0,
                        resource: wgpu::BindingResource::TextureView(texture_view),
                    },
                    wgpu::BindGroupEntry {
                        binding: 1,
                        resource: wgpu::BindingResource::Sampler(&self.image_renderer.sampler),
                    },
                ],
                label: Some("diffuse_bind_group"),
            });
            self.render_pass
                .set_bind_group(0, Some(&diffuse_bind_group), &[]);
        }

        ImageInstance::set_instance_buffer(self, display_area_px, clip, opaque);

        self.render_pass.draw(0..Vertex::VERTICES.len() as _, 0..1); // 1 bc we only draw 1 image at a time (which I am not happy about)
    }

    fn draw_primitive_element(
        &mut self,
        element: &UIPrimitiveElement,
        display_area_px: DisplayAreaPx,
        clip: Option<Clip>,
    ) {
        match element {
            // drawn in batches (`draw_primitive_scene`)
            UIPrimitiveElement::RoundRect(_)
            | UIPrimitiveElement::Text(..)
            | UIPrimitiveElement::CharGrid(_) => {}
            UIPrimitiveElement::Texture(texture) => {
                let size = texture.view.texture().size();
                let drawn = display_area_px.size();
                let view = match &texture.mipmaps {
                    Some(mipmaps) if drawn.width < size.width || drawn.height < size.height => {
                        mipmaps.view(self.device, self.queue)
                    }
                    _ => &texture.view,
                };
                self.draw_texture(view, display_area_px, clip, texture.opaque);
            }
            UIPrimitiveElement::Image(image) => {
                if let Some(view) = self
                    .image_cache
                    .get(self.device, self.queue, image)
                    .cloned()
                {
                    self.draw_texture(&view, display_area_px, clip, false);
                }
            }
        }
    }

    /// Draws only in `area` (scene px, inside what the surface shows)
    fn scissor(&mut self, area: DisplayAreaPx) {
        let [x, y] = self.origin.map(|coord| coord as i32);
        let size = area.size();
        let [[left, top], _] = area.0;
        // inside the surface, so non-negative
        self.render_pass.set_scissor_rect(
            (left - x).cast_unsigned(),
            (top - y).cast_unsigned(),
            size.width,
            size.height,
        );
    }

    /// Draws the batch so far, each instance cut by its own bounds (so unscissored)
    fn flush(&mut self, batch: &mut Option<Batch>, shown: DisplayAreaPx) {
        let Some(batch) = batch.take() else {
            return;
        };
        self.scissor(shown);
        self.image_bound = false;
        match batch {
            Batch::Text(instances) => {
                if instances.is_empty() {
                    return;
                }
                self.text_renderer.draw(&mut self.render_pass, instances);
                profile::add("text draws", 1.0);
            }
            Batch::Rects(bytes) => {
                let count = (bytes.end - bytes.start) / size_of::<RoundRectInstance>() as u64;
                let renderer = self.rectangle_renderer;
                self.render_pass.set_pipeline(&renderer.render_pipeline);
                self.render_pass
                    .set_bind_group(0, Some(&renderer.bind_group), &[]);
                self.render_pass
                    .set_vertex_buffer(0, self.instances.slice(bytes));
                self.render_pass.draw(0..6, 0..count as u32);
                profile::add("rect draws", 1.0);
            }
        }
    }

    /// Only the elements on the surface (eg not another monitor's), each cut to its visible part: images by a
    /// scissor (their pipeline draws one triangle over the whole surface, so otherwise every image shades every
    /// pixel), rects, text and grids by their quads. Consecutive rects are one draw, as are consecutive text and
    /// grids (`TextRenderer::prepare` made their glyphs).
    fn draw_primitive_scene(&mut self, scene: &PrimitiveScene, size: [u32; 2]) {
        let mut shown = shown_area(self.origin, size);
        let mut batch: Option<Batch> = None;
        if let Some(limit) = self.limit {
            shown = shown.intersection(limit);
            if shown.size().width == 0 || shown.size().height == 0 {
                return;
            }
            // cleared like the pass would (black, opaque), as the first rect drawn
            let black = RoundRect {
                corner_radius: 0.0,
                border_width: 0.0,
                main_color: [0.0, 0.0, 0.0, 1.0],
                border_color: [0.0; 4],
            };
            batch = Some(Batch::Rects(self.push_rect(&black, shown, None, shown)));
        }
        for (index, (element, display_area_px, clip)) in scene.elements.iter().enumerate() {
            let Some(visible) = visible_area(*display_area_px, *clip, shown) else {
                continue;
            };
            match element {
                UIPrimitiveElement::Text(..) | UIPrimitiveElement::CharGrid(_) => {
                    let instances = self.text_renderer.instances(index);
                    if let Some(Batch::Text(batch)) = &mut batch {
                        batch.end = instances.end;
                    } else {
                        self.flush(&mut batch, shown);
                        batch = Some(Batch::Text(instances));
                    }
                    continue;
                }
                UIPrimitiveElement::RoundRect(round_rect) => {
                    if !matches!(batch, Some(Batch::Rects(_))) {
                        self.flush(&mut batch, shown);
                    }
                    let bytes = self.push_rect(round_rect, *display_area_px, *clip, visible);
                    if let Some(Batch::Rects(batch)) = &mut batch {
                        batch.end = bytes.end;
                    } else {
                        batch = Some(Batch::Rects(bytes));
                    }
                    continue;
                }
                _ => {}
            }
            self.flush(&mut batch, shown);
            self.scissor(visible);
            self.draw_primitive_element(element, *display_area_px, *clip);
        }
        self.flush(&mut batch, shown);
    }
}

/// The scene px a surface of `size` shows from `origin` (its top left)
pub(super) fn shown_area(origin: [f32; 2], [width, height]: [u32; 2]) -> DisplayAreaPx {
    let [x, y] = origin.map(|coord| coord as i32);
    DisplayAreaPx::new(x, y, x + width.cast_signed(), y + height.cast_signed())
}

/// What of an element shows: its area cut by its clip and the surface's `shown` area; `None` if nothing
pub(super) fn visible_area(
    area: DisplayAreaPx,
    clip: Option<Clip>,
    shown: DisplayAreaPx,
) -> Option<DisplayAreaPx> {
    let mut visible = area.intersection(shown);
    if let Some(clip) = clip {
        visible = visible.intersection(clip.area);
    }
    let size = visible.size();
    (size.width > 0 && size.height > 0).then_some(visible)
}

/// What shows on `shown` differs between the scenes `old` and `new`: elements, where, or in what order
pub(super) fn changed_on(old: &PrimitiveScene, new: &PrimitiveScene, shown: DisplayAreaPx) -> bool {
    fn on(scene: &PrimitiveScene, shown: DisplayAreaPx) -> impl Iterator<Item = &SceneElement> {
        scene
            .elements
            .iter()
            .filter(move |(_, area, clip)| visible_area(*area, *clip, shown).is_some())
    }
    !on(old, shown).eq(on(new, shown))
}

/// The elements of `scene` showing on `shown`, for `damage`
pub(super) fn shown_elements(scene: &PrimitiveScene, shown: DisplayAreaPx) -> Vec<SceneElement> {
    scene
        .elements
        .iter()
        .filter(|(_, area, clip)| visible_area(*area, *clip, shown).is_some())
        .cloned()
        .collect()
}

/// Where a frame changes (scene px): at most `Region::MAX` areas (past it, the two whose union grows least merge)
#[derive(Clone, Debug, Default)]
pub(super) struct Region(Vec<DisplayAreaPx>);
/// The same areas, in any order
impl PartialEq for Region {
    fn eq(&self, other: &Self) -> bool {
        self.0.len() == other.0.len() && self.0.iter().all(|area| other.0.contains(area))
    }
}
impl Region {
    const MAX: usize = 4;

    pub(super) fn areas(&self) -> &[DisplayAreaPx] {
        &self.0
    }

    pub(super) fn add(&mut self, area: DisplayAreaPx) {
        if pixels(area) == 0 || self.0.iter().any(|kept| contains(*kept, area)) {
            return;
        }
        self.0.retain(|kept| !contains(area, *kept));
        self.0.push(area);
        while self.0.len() > Self::MAX {
            let mut cheapest = (0, 1, i64::MAX);
            for (i, a) in self.0.iter().enumerate() {
                for (j, b) in self.0.iter().enumerate().skip(i + 1) {
                    let growth = pixels(a.union(*b)) - pixels(*a) - pixels(*b);
                    if growth < cheapest.2 {
                        cheapest = (i, j, growth);
                    }
                }
            }
            let (i, j, _) = cheapest;
            let merged = self.0.swap_remove(j).union(self.0[i]);
            self.0.retain(|kept| !contains(merged, *kept));
            self.0.push(merged);
        }
    }

    #[must_use]
    pub(super) fn union(mut self, other: &Self) -> Self {
        for area in &other.0 {
            self.add(*area);
        }
        self
    }

    /// It covers all of `area`
    pub(super) fn covers(&self, area: DisplayAreaPx) -> bool {
        self.0.iter().any(|kept| contains(*kept, area))
    }
}
impl From<DisplayAreaPx> for Region {
    fn from(area: DisplayAreaPx) -> Self {
        let mut region = Self::default();
        region.add(area);
        region
    }
}

fn pixels(area: DisplayAreaPx) -> i64 {
    let size = area.size();
    i64::from(size.width) * i64::from(size.height)
}

fn contains(outer: DisplayAreaPx, inner: DisplayAreaPx) -> bool {
    let ([[l1, t1], [r1, b1]], [[l2, t2], [r2, b2]]) = (outer.0, inner.0);
    l1 <= l2 && t1 <= t2 && r2 <= r1 && b2 <= b1
}

/// Where on `shown` drawing `new` over `old` (each `shown_elements`) changes pixels. A pixel changes only if
/// the elements covering it change: the same ones in the same order draw it the same. So elements are matched
/// in order (as many: by index; else each new one to the next equal old one); unmatched ones are damage, and
/// matched ones only where they differ (a texture updated in place: its updates' regions, eg a client's damage).
pub(super) fn damage(old: &[SceneElement], new: &[SceneElement], shown: DisplayAreaPx) -> Region {
    let mut region = Region::default();
    let add = |region: &mut Region, (_, area, clip): &SceneElement| {
        if let Some(visible) = visible_area(*area, *clip, shown) {
            region.add(visible);
        }
    };
    let start = old
        .iter()
        .zip(new)
        .take_while(|(old, new)| old == new)
        .count();
    let end = old[start..]
        .iter()
        .rev()
        .zip(new[start..].iter().rev())
        .take_while(|(old, new)| old == new)
        .count();
    let (old, new) = (&old[start..old.len() - end], &new[start..new.len() - end]);
    if old.len() == new.len() {
        for (old, new) in old.iter().zip(new) {
            changed(&mut region, old, new, shown);
        }
        return region;
    }
    let mut from = 0;
    for element in new {
        let matched = old[from..]
            .iter()
            .position(|old| old == element || updated(old, element).is_some());
        if let Some(skipped) = matched {
            for gone in &old[from..from + skipped] {
                add(&mut region, gone);
            }
            changed(&mut region, &old[from + skipped], element, shown);
            from += skipped + 1;
        } else {
            add(&mut region, element);
        }
    }
    for gone in &old[from..] {
        add(&mut region, gone);
    }
    region
}

/// `new` is `old`'s texture, in the same place, updated in place since: where (texture px)
fn updated(old: &SceneElement, new: &SceneElement) -> Option<Vec<[u32; 4]>> {
    match (old, new) {
        (
            (UIPrimitiveElement::Texture(old), old_area, old_clip),
            (UIPrimitiveElement::Texture(new), area, clip),
        ) if old_area == area && old_clip == clip => new.updated_since(old),
        _ => None,
    }
}

/// Adds where drawing `new` instead of `old` (at the same place in the order) changes pixels
fn changed(region: &mut Region, old: &SceneElement, new: &SceneElement, shown: DisplayAreaPx) {
    if old == new {
        return;
    }
    if let Some(updates) = updated(old, new) {
        let (UIPrimitiveElement::Texture(texture), area, clip) = new else {
            unreachable!("updated only matches textures")
        };
        if let Some(visible) = visible_area(*area, *clip, shown) {
            let size = texture.view.texture().size();
            for update in updates {
                region.add(
                    scene_area(update, [size.width, size.height], *area).intersection(visible),
                );
            }
        }
        return;
    }
    for (_, area, clip) in [old, new] {
        if let Some(visible) = visible_area(*area, *clip, shown) {
            region.add(visible);
        }
    }
}

/// Where the `[x, y, width, height]` texels of a `texture` size texture drawn over `area` show, with what
/// filtering reaches from them (a texel drawn large, a mip level's blocks drawn small)
fn scene_area(
    [x, y, width, height]: [u32; 4],
    texture: [u32; 2],
    area: DisplayAreaPx,
) -> DisplayAreaPx {
    let [[left, top], [right, bottom]] = area.0;
    let [scale_x, scale_y] = [
        (right - left) as f32 / texture[0].max(1) as f32,
        (bottom - top) as f32 / texture[1].max(1) as f32,
    ];
    let margin = scale_x.max(scale_y).ceil() as i32 + 3;
    DisplayAreaPx::new(
        left + (x as f32 * scale_x).floor() as i32 - margin,
        top + (y as f32 * scale_y).floor() as i32 - margin,
        left + ((x + width) as f32 * scale_x).ceil() as i32 + margin,
        top + ((y + height) as f32 * scale_y).ceil() as i32 + margin,
    )
}

/// `UIDisplay::draw` didn't draw this time
pub(super) enum Skipped {
    /// The surface was configured again, so drawing again now can work
    Reconfigured,
    /// Eg the window is hidden: a later redraw may draw
    Later,
}

/// A drawn frame being copied into a buffer
struct FrameCopy {
    buffer: wgpu::Buffer,
    origin: [u32; 2],
    width: u32,
    height: u32,
    /// Rows are padded to `wgpu::COPY_BYTES_PER_ROW_ALIGNMENT`
    padded_row: u32,
    /// The frame is R,G,B,A rather than B,G,R,A
    swap_red_blue: bool,
}
impl FrameCopy {
    /// Copies `texture` (drawn from `origin`) once `encoder` is submitted; `None` if it can't be copied
    fn start(
        device: &Device,
        encoder: &mut wgpu::CommandEncoder,
        texture: &wgpu::Texture,
        origin: [u32; 2],
    ) -> Option<Self> {
        if !texture.usage().contains(wgpu::TextureUsages::COPY_SRC) {
            return None;
        }
        let swap_red_blue = match texture.format() {
            wgpu::TextureFormat::Bgra8Unorm | wgpu::TextureFormat::Bgra8UnormSrgb => false,
            wgpu::TextureFormat::Rgba8Unorm | wgpu::TextureFormat::Rgba8UnormSrgb => true,
            _ => return None,
        };
        let (width, height) = (texture.width(), texture.height());
        let padded_row = (width * 4).next_multiple_of(wgpu::COPY_BYTES_PER_ROW_ALIGNMENT);
        let buffer = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("capture_buffer"),
            size: u64::from(padded_row) * u64::from(height),
            usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
            mapped_at_creation: false,
        });
        encoder.copy_texture_to_buffer(
            texture.as_image_copy(),
            wgpu::TexelCopyBufferInfo {
                buffer: &buffer,
                layout: wgpu::TexelCopyBufferLayout {
                    offset: 0,
                    bytes_per_row: Some(padded_row),
                    rows_per_image: None,
                },
            },
            texture.size(),
        );
        Some(Self {
            buffer,
            origin,
            width,
            height,
            padded_row,
            swap_red_blue,
        })
    }

    /// Blocks until the copy is done
    fn finish(self, device: &Device) -> Option<CapturedFrame> {
        let (tx, rx) = mpsc::channel();
        self.buffer
            .map_async(wgpu::MapMode::Read, .., move |result| {
                let _ = tx.send(result);
            });
        device.poll(wgpu::PollType::wait_indefinitely()).ok()?;
        rx.recv().ok()?.ok()?;

        let mapped = self.buffer.get_mapped_range(..);
        let row_len = self.width as usize * 4;
        let mut bgra = Vec::with_capacity(row_len * self.height as usize);
        for row in mapped.chunks_exact(self.padded_row as usize) {
            bgra.extend_from_slice(&row[..row_len]);
        }
        if self.swap_red_blue {
            for pixel in bgra.as_chunks_mut::<4>().0 {
                pixel.swap(0, 2);
            }
        }
        Some(CapturedFrame {
            origin: self.origin,
            width: self.width,
            height: self.height,
            bgra,
        })
    }
}

/// The scene's textures' `GpuWork` not yet done (`TextureElement::pending`). Submitted on its own before the
/// frame, since making mipmaps (while drawing) reads them.
pub(super) fn do_pending(device: &Device, queue: &wgpu::Queue, content: &PrimitiveScene) {
    let start = profile::start();
    let works: Vec<_> = content
        .elements
        .iter()
        .filter_map(|(element, _, _)| match element {
            UIPrimitiveElement::Texture(texture) => texture.pending.as_ref()?.take(),
            _ => None,
        })
        .collect();
    if works.is_empty() {
        return;
    }
    let mut encoder = device.create_command_encoder(&wgpu::CommandEncoderDescriptor {
        label: Some("pending"),
    });
    for work in &works {
        work.encode(&mut encoder);
    }
    queue.submit([encoder.finish()]);
    profile::add("pending", works.len() as f64);
    profile::add_since("pending ms", start);
}

/// The frame's one pass, cleared to opaque black unless `keep` (a partial redraw clears its part itself)
fn begin_pass<'encoder>(
    encoder: &'encoder mut wgpu::CommandEncoder,
    view: &TextureView,
    timestamp_writes: Option<wgpu::RenderPassTimestampWrites<'_>>,
    keep: bool,
) -> wgpu::RenderPass<'encoder> {
    encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
        label: Some("Render Pass"),
        color_attachments: &[Some(wgpu::RenderPassColorAttachment {
            view,
            resolve_target: None,
            ops: wgpu::Operations {
                // I don't really understand the other junk here,
                // but this is the background
                load: if keep {
                    wgpu::LoadOp::Load
                } else {
                    wgpu::LoadOp::Clear(wgpu::Color {
                        r: 0.0,
                        g: 0.0,
                        b: 0.0,
                        // if this isn't opaque, weird artifacts appear
                        a: 1.0,
                    })
                },
                store: wgpu::StoreOp::Store,
            },
            depth_slice: None,
        })],
        depth_stencil_attachment: None,
        occlusion_query_set: None,
        timestamp_writes,
        multiview_mask: None,
    })
}

impl UIDisplay {
    /// With `capture`, also copies the frame out (`Ok(None)` if it couldn't be).
    /// `origin`: the scene px drawn at the surface's top left
    ///
    /// REVIEW: move somewhere else?
    pub(super) fn draw(
        wgpu_data: &mut WgpuData,
        content: &PrimitiveScene,
        capture: bool,
        origin: [u32; 2],
    ) -> Result<Option<CapturedFrame>, Skipped> {
        let Some(surface) = &wgpu_data.surface else {
            return Err(Skipped::Later);
        };
        let acquire = profile::start();
        let output = match surface.get_current_texture() {
            wgpu::CurrentSurfaceTexture::Success(output) => output,
            wgpu::CurrentSurfaceTexture::Suboptimal(output) => {
                // still usable this frame; reconfiguring must wait until `output` is
                // presented/dropped, so just render as-is and let the next acquire
                // (which will report `Outdated` if still mismatched) trigger reconfigure
                output
            }
            wgpu::CurrentSurfaceTexture::Timeout | wgpu::CurrentSurfaceTexture::Occluded => {
                return Err(Skipped::Later);
            }
            wgpu::CurrentSurfaceTexture::Outdated | wgpu::CurrentSurfaceTexture::Lost => {
                surface.configure(&wgpu_data.device, &wgpu_data.surface_config);
                return Err(Skipped::Reconfigured);
            }
            wgpu::CurrentSurfaceTexture::Validation => {
                log::error!("wgpu surface validation error while acquiring frame");
                return Err(Skipped::Later);
            }
        };
        wgpu_data.profile.add_since("acquire", acquire);
        let copy = Self::render(wgpu_data, &output.texture, content, capture, origin, None);
        wgpu_data.profile.time("present", || output.present());
        wgpu_data.profile.frame_done();
        // the only surface, so the scene was all drawn
        wgpu_data.forget_undrawn();
        Ok(copy.and_then(|copy| copy.finish(&wgpu_data.device)))
    }

    /// Like `draw`, into `texture` (of the format `wgpu_data` draws in), only `limit` (scene px) if given, the rest
    /// kept. It is drawn once the GPU gets to it, so wait for the queue before showing it elsewhere.
    pub(super) fn draw_to(
        wgpu_data: &mut WgpuData,
        texture: &wgpu::Texture,
        content: &PrimitiveScene,
        capture: bool,
        origin: [u32; 2],
        limit: Option<&Region>,
    ) -> Option<CapturedFrame> {
        let copy = Self::render(wgpu_data, texture, content, capture, origin, limit);
        copy.and_then(|copy| copy.finish(&wgpu_data.device))
    }

    /// Draws into `texture` (only `limit` if given: the scene once per area) and submits it, copying it out if
    /// `capture`
    fn render(
        wgpu_data: &mut WgpuData,
        texture: &wgpu::Texture,
        content: &PrimitiveScene,
        capture: bool,
        origin: [u32; 2],
        limit: Option<&Region>,
    ) -> Option<FrameCopy> {
        let WgpuData {
            device,
            queue,
            image_cache,
            instances,
            text_renderer,
            rectangle_renderer,
            image_renderer,
            vertex_buffer,
            profile,
            gpu_timer,
            ..
        } = wgpu_data;
        let start = profile::start();
        if let Some(gpu_timer) = gpu_timer.as_mut() {
            gpu_timer.collect(device, profile);
        }
        do_pending(device, queue, content);
        // and the black rect clearing each area of a partial redraw
        let draws = limit.map_or(1, |region| region.areas().len());
        instances.prepare(device, (content.elements.len() + 1) * draws);
        let size = [texture.width(), texture.height()];
        let origin_px = origin;
        let origin = origin.map(|coord| coord as f32);
        text_renderer.prepare(device, queue, content, origin, size);
        rectangle_renderer.prepare(queue, size);
        let view = texture.create_view(&wgpu::TextureViewDescriptor::default());

        let mut encoder = device.create_command_encoder(&wgpu::CommandEncoderDescriptor {
            label: Some("Render Encoder"),
        });

        {
            let render_pass = begin_pass(
                &mut encoder,
                &view,
                gpu_timer.as_mut().and_then(GpuTimer::begin),
                limit.is_some(),
            );

            let mut drawing_shared_data = DrawingSharedData {
                render_pass,
                rectangle_renderer,
                image_renderer,
                text_renderer,
                vertex_buffer,
                image_cache,
                instances,
                profile,
                device,
                queue,
                origin,
                image_bound: false,
                limit: None,
            };

            let encode = profile::start();
            if let Some(region) = limit {
                for area in region.areas() {
                    drawing_shared_data.limit = Some(*area);
                    drawing_shared_data.draw_primitive_scene(content, size);
                }
            } else {
                drawing_shared_data.draw_primitive_scene(content, size);
            }
            drawing_shared_data.profile.add_since("encode", encode);
        }
        if let Some(gpu_timer) = gpu_timer {
            gpu_timer.resolve(&mut encoder);
        }
        instances.upload(queue);

        let copy = capture
            .then(|| FrameCopy::start(device, &mut encoder, texture, origin_px))
            .flatten();
        queue.submit(iter::once(encoder.finish()));
        if let Some(gpu_timer) = gpu_timer {
            gpu_timer.submitted();
        }
        profile.add("elements", content.elements.len() as f64);
        profile.add_since("render", start);
        copy
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ui_element::TextureElement;

    fn rect(color: f32, area: [i32; 4]) -> SceneElement {
        let [left, top, right, bottom] = area;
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

    fn scene(elements: Vec<SceneElement>) -> PrimitiveScene {
        PrimitiveScene {
            elements,
            ..PrimitiveScene::new_empty()
        }
    }

    #[test]
    fn changed_only_where_shown() {
        // two monitors side by side
        let left = shown_area([0.0, 0.0], [100, 100]);
        let right = shown_area([100.0, 0.0], [100, 100]);
        let base = vec![rect(0.0, [0, 0, 200, 100]), rect(0.5, [10, 10, 20, 20])];
        let old = scene(base.clone());

        assert!(!changed_on(&old, &scene(base.clone()), left));

        // the small rect recolored: only the left monitor changed
        let mut recolored = base.clone();
        recolored[1] = rect(1.0, [10, 10, 20, 20]);
        let recolored = scene(recolored);
        assert!(changed_on(&old, &recolored, left));
        assert!(!changed_on(&old, &recolored, right));

        // moved across: both
        let mut moved = base.clone();
        moved[1] = rect(0.5, [110, 10, 120, 20]);
        let moved = scene(moved);
        assert!(changed_on(&old, &moved, left));
        assert!(changed_on(&old, &moved, right));

        // order is what's on top
        let swapped = scene(base.iter().rev().cloned().collect());
        assert!(changed_on(&old, &swapped, left));

        // added off both monitors, or clipped away: nothing
        let mut off = base.clone();
        off.push(rect(1.0, [300, 300, 310, 310]));
        let mut clipped = rect(1.0, [10, 10, 20, 20]);
        let empty = DisplayAreaPx::new(50, 50, 50, 50);
        clipped.2 = Some(Clip {
            area: empty,
            rounded: empty,
            radius: 0.0,
        });
        off.push(clipped);
        let off = scene(off);
        assert!(!changed_on(&old, &off, left));
        assert!(!changed_on(&old, &off, right));
    }

    /// A renderer on any GPU; `None` without one (the test is skipped)
    fn renderer() -> Option<WgpuData> {
        let instance = wgpu::Instance::new(wgpu::InstanceDescriptor::new_without_display_handle());
        let adapter =
            pollster::block_on(instance.request_adapter(&wgpu::RequestAdapterOptions::default()))
                .ok()?;
        let (device, queue) =
            pollster::block_on(adapter.request_device(&wgpu::DeviceDescriptor::default())).ok()?;
        Some(WgpuData::offscreen(
            wgpu::TextureFormat::Rgba8UnormSrgb,
            device,
            queue,
        ))
    }

    fn target(renderer: &WgpuData, [width, height]: [u32; 2]) -> wgpu::Texture {
        renderer.device.create_texture(&wgpu::TextureDescriptor {
            label: None,
            size: wgpu::Extent3d {
                width,
                height,
                depth_or_array_layers: 1,
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: wgpu::TextureFormat::Rgba8UnormSrgb,
            usage: wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::COPY_SRC,
            view_formats: &[],
        })
    }

    fn text(text: &str, area: [i32; 4]) -> SceneElement {
        let [left, top, right, bottom] = area;
        (
            UIPrimitiveElement::Text(
                vec![crate::text::Span::new(text, crate::color::Color::WHITE)],
                1.0,
            ),
            DisplayAreaPx::new(left, top, right, bottom),
            None,
        )
    }

    fn bordered(area: [i32; 4], clip: Option<[i32; 4]>) -> SceneElement {
        let [left, top, right, bottom] = area;
        let clip = clip.map(|[left, top, right, bottom]| {
            let area = DisplayAreaPx::new(left, top, right, bottom);
            Clip {
                area,
                rounded: area,
                radius: 6.0,
            }
        });
        (
            UIPrimitiveElement::RoundRect(RoundRect {
                corner_radius: 8.0,
                border_width: 3.0,
                main_color: [0.2, 0.4, 0.6, 0.7],
                border_color: [0.9, 0.9, 0.1, 1.0],
            }),
            DisplayAreaPx::new(left, top, right, bottom),
            clip,
        )
    }

    /// Redrawing only the damage over the old frame gives the new frame drawn whole (eg a second monitor's)
    #[test]
    fn partial_redraw_matches_full() {
        let Some(mut renderer) = renderer() else {
            eprintln!("no GPU: skipped");
            return;
        };
        let size = [160, 120];
        for origin in [[0, 0], [100, 40]] {
            let [x, y] = origin.map(u32::cast_signed);
            let at =
                |[left, top, right, bottom]: [i32; 4]| [left + x, top + y, right + x, bottom + y];
            let old = scene(vec![
                rect(0.1, at([0, 0, 160, 120])),
                bordered(at([10, 10, 70, 60]), None),
                text("old text", at([10, 70, 150, 90])),
                bordered(at([90, 10, 150, 60]), Some(at([95, 15, 140, 50]))),
                rect(0.9, at([140, 100, 200, 160])),
            ]);
            let new = scene(vec![
                rect(0.1, at([0, 0, 160, 120])),
                // moved
                bordered(at([20, 15, 80, 65]), None),
                text("new text", at([10, 70, 150, 90])),
                bordered(at([90, 10, 150, 60]), Some(at([95, 15, 140, 50]))),
                rect(0.5, at([140, 100, 200, 160])),
                // added
                text("+", at([0, 100, 20, 120])),
            ]);
            let shown = shown_area(origin.map(|coord| coord as f32), size);
            let damage = damage(
                &shown_elements(&old, shown),
                &shown_elements(&new, shown),
                shown,
            );
            assert!(!damage.covers(shown));

            let partial = target(&renderer, size);
            UIDisplay::draw_to(&mut renderer, &partial, &old, false, origin, None);
            let partial =
                UIDisplay::draw_to(&mut renderer, &partial, &new, true, origin, Some(&damage));
            let whole = target(&renderer, size);
            let whole = UIDisplay::draw_to(&mut renderer, &whole, &new, true, origin, None);
            assert!(
                partial.expect("copied").bgra == whole.expect("copied").bgra,
                "at {origin:?}"
            );
        }
    }

    fn region(areas: &[[i32; 4]]) -> Region {
        let mut region = Region::default();
        for &[left, top, right, bottom] in areas {
            region.add(DisplayAreaPx::new(left, top, right, bottom));
        }
        region
    }

    #[test]
    fn damage_covers_changes() {
        let shown = shown_area([0.0, 0.0], [100, 100]);
        let old = vec![rect(0.0, [0, 0, 100, 100]), rect(0.5, [10, 10, 20, 20])];
        // nothing
        assert_eq!(damage(&old, &old, shown), Region::default());
        // recolored: just it
        let mut recolored = old.clone();
        recolored[1] = rect(1.0, [10, 10, 20, 20]);
        assert_eq!(damage(&old, &recolored, shown), region(&[[10, 10, 20, 20]]));
        // moved: where it was and is
        let mut moved = old.clone();
        moved[1] = rect(0.5, [30, 30, 40, 40]);
        assert_eq!(
            damage(&old, &moved, shown),
            region(&[[10, 10, 20, 20], [30, 30, 40, 40]])
        );
        // added on top, cut to the surface
        let mut added = old.clone();
        added.push(rect(1.0, [90, 90, 120, 120]));
        assert_eq!(damage(&old, &added, shown), region(&[[90, 90, 100, 100]]));
        // removed from under the top one
        let removed = vec![old[1].clone()];
        assert!(damage(&old, &removed, shown).covers(shown));
    }

    #[test]
    fn insert_damages_only_itself() {
        let shown = shown_area([0.0, 0.0], [100, 100]);
        let old = vec![
            rect(0.0, [0, 0, 100, 100]),
            rect(0.1, [10, 10, 20, 20]),
            rect(0.2, [30, 30, 40, 40]),
            rect(0.3, [50, 50, 60, 60]),
        ];
        let mut inserted = old.clone();
        inserted.insert(2, rect(1.0, [70, 0, 80, 10]));
        // recolored too, so not just a common start and end
        inserted[1] = rect(0.9, [10, 10, 20, 20]);
        assert_eq!(
            damage(&old, &inserted, shown),
            region(&[[10, 10, 20, 20], [70, 0, 80, 10]])
        );
    }

    #[test]
    fn region_merges_closest() {
        let mut far = region(&[
            [0, 0, 10, 10],
            [90, 0, 100, 10],
            [0, 90, 10, 100],
            [90, 90, 100, 100],
        ]);
        far.add(DisplayAreaPx::new(12, 0, 20, 10));
        assert_eq!(
            far,
            region(&[
                [0, 0, 20, 10],
                [90, 0, 100, 10],
                [0, 90, 10, 100],
                [90, 90, 100, 100],
            ])
        );
        // inside one: nothing new
        far.add(DisplayAreaPx::new(2, 2, 5, 5));
        assert_eq!(far.areas().len(), 4);
    }

    /// A texture of `size`, sampled and written to
    fn source(renderer: &WgpuData, [width, height]: [u32; 2]) -> wgpu::Texture {
        renderer.device.create_texture(&wgpu::TextureDescriptor {
            label: None,
            size: wgpu::Extent3d {
                width,
                height,
                depth_or_array_layers: 1,
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: wgpu::TextureFormat::Rgba8UnormSrgb,
            usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
            view_formats: &[],
        })
    }

    /// Fills `[x, y, width, height]` of `texture` with a gradient tinted `tint`
    fn fill(
        renderer: &WgpuData,
        texture: &wgpu::Texture,
        [x, y, width, height]: [u32; 4],
        tint: u8,
    ) {
        let pixels: Vec<u8> = (0..width * height)
            .flat_map(|i| [(i * 7) as u8, tint, (i * 3) as u8, 255])
            .collect();
        renderer.queue.write_texture(
            wgpu::TexelCopyTextureInfo {
                texture,
                mip_level: 0,
                origin: wgpu::Origin3d { x, y, z: 0 },
                aspect: wgpu::TextureAspect::All,
            },
            &pixels,
            wgpu::TexelCopyBufferLayout {
                offset: 0,
                bytes_per_row: Some(width * 4),
                rows_per_image: Some(height),
            },
            wgpu::Extent3d {
                width,
                height,
                depth_or_array_layers: 1,
            },
        );
    }

    #[test]
    fn update_damages_its_regions() {
        let Some(renderer) = renderer() else {
            eprintln!("no GPU: skipped");
            return;
        };
        let texture = source(&renderer, [40, 30]);
        let view = texture.create_view(&wgpu::TextureViewDescriptor::default());
        let first = TextureElement::from(view).updated(vec![[0, 0, 40, 30]]);
        let second = first.updated(vec![[5, 5, 4, 3]]);
        let third = second.updated(vec![[30, 20, 2, 2]]);
        // drawn twice as large
        let at = |texture: &TextureElement| {
            (
                UIPrimitiveElement::Texture(texture.clone()),
                DisplayAreaPx::new(10, 10, 90, 70),
                None,
            )
        };
        let shown = shown_area([0.0, 0.0], [100, 100]);
        let between =
            |old: &TextureElement, new: &TextureElement| damage(&[at(old)], &[at(new)], shown);
        // the texels, doubled, and what filtering reaches (2 + 3 px)
        assert_eq!(between(&first, &second), region(&[[15, 15, 33, 31]]));
        assert_eq!(
            between(&first, &third),
            region(&[[15, 15, 33, 31], [65, 45, 79, 59]])
        );
        // another texture, or moved: all of it
        let other = TextureElement::from(
            source(&renderer, [40, 30]).create_view(&wgpu::TextureViewDescriptor::default()),
        );
        assert_eq!(between(&first, &other), region(&[[10, 10, 90, 70]]));
        let mut moved = at(&second);
        moved.1 = DisplayAreaPx::new(0, 0, 80, 60);
        assert_eq!(
            damage(&[at(&first)], &[moved], shown),
            region(&[[10, 10, 90, 70], [0, 0, 80, 60]])
        );
    }

    /// Redrawing only an updated texture's regions gives what drawing it whole does
    #[test]
    fn partial_redraw_of_update_matches_full() {
        let Some(mut renderer) = renderer() else {
            eprintln!("no GPU: skipped");
            return;
        };
        let size = [100, 80];
        let texture = source(&renderer, [40, 30]);
        fill(&renderer, &texture, [0, 0, 40, 30], 0);
        let view = texture.create_view(&wgpu::TextureViewDescriptor::default());
        let old = TextureElement::from(view).updated(vec![[0, 0, 40, 30]]);
        let scene_of = |texture: &TextureElement| {
            scene(vec![
                rect(0.1, [0, 0, 100, 80]),
                (
                    UIPrimitiveElement::Texture(texture.clone()),
                    DisplayAreaPx::new(10, 10, 90, 70),
                    None,
                ),
                // over it
                bordered([20, 20, 50, 40], None),
            ])
        };
        let partial = target(&renderer, size);
        UIDisplay::draw_to(
            &mut renderer,
            &partial,
            &scene_of(&old),
            false,
            [0, 0],
            None,
        );

        fill(&renderer, &texture, [5, 5, 4, 3], 200);
        fill(&renderer, &texture, [30, 20, 3, 4], 100);
        let new = old.updated(vec![[5, 5, 4, 3], [30, 20, 3, 4]]);
        let shown = shown_area([0.0, 0.0], size);
        let (old, new) = (scene_of(&old), scene_of(&new));
        let damage = damage(
            &shown_elements(&old, shown),
            &shown_elements(&new, shown),
            shown,
        );
        assert_eq!(damage.areas().len(), 2);
        let partial =
            UIDisplay::draw_to(&mut renderer, &partial, &new, true, [0, 0], Some(&damage));
        let whole = target(&renderer, size);
        let whole = UIDisplay::draw_to(&mut renderer, &whole, &new, true, [0, 0], None);
        assert!(partial.expect("copied").bgra == whole.expect("copied").bgra);
    }
}
