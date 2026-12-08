//! Since this is a private module, I can just make all the structs and fields pub as needed

use super::text::TextRenderer;
use super::{CapturedFrame, UIDisplay};
use crate::profile::{self, GpuTimer, Profile};
use crate::{
    display_units::DisplayAreaPx,
    ui_element::{Clip, Image, PrimitiveScene, RoundRect, UIPrimitiveElement},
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

    /// Large triangle trick to cover the whole screen
    /// https://webgpufundamentals.org/webgpu/lessons/webgpu-large-triangle-to-cover-clip-space.html (allegedly 5%)
    /// TODO: Doing two triangles for tight rectangles will probably boost speed much more, but I might end up only needing one render call so idk...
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
        let start = self.bytes.len() as u64;
        self.bytes.extend_from_slice(bytemuck::bytes_of(&instance));
        let buffer = self.buffer.as_ref().expect("prepared before drawing");
        render_pass.set_vertex_buffer(1, buffer.slice(start..self.bytes.len() as u64));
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
}
impl RoundRectInstance {
    const ATTRIBS: [wgpu::VertexAttribute; 9] = wgpu::vertex_attr_array![
        1 => Float32x2,
        2 => Float32x2,
        3 => Float32,
        4 => Float32,
        5 => Float32x4,
        6 => Float32x4,
        7 => Float32x2,
        8 => Float32x2,
        9 => Float32,
    ];

    pub(super) const fn desc() -> wgpu::VertexBufferLayout<'static> {
        wgpu::VertexBufferLayout {
            array_stride: size_of::<Self>() as wgpu::BufferAddress,
            step_mode: wgpu::VertexStepMode::Instance,
            attributes: &Self::ATTRIBS,
        }
    }
}

pub struct RectangleRenderer {
    render_pipeline: RenderPipeline,
}
impl RectangleRenderer {
    pub fn new(device: &Device, surface_config: &SurfaceConfiguration) -> Self {
        let rectangle_render_pipeline_layout =
            device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
                label: Some("Render Pipeline Layout"),
                bind_group_layouts: &[],
                immediate_size: 0,
            });
        let rectangle_shader = device.create_shader_module(include_wgsl!("rectangle_shader.wgsl"));
        let render_pipeline = device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
            label: Some("Rectangle Render Pipeline"),
            layout: Some(&rectangle_render_pipeline_layout),
            vertex: wgpu::VertexState {
                module: &rectangle_shader,
                entry_point: Some("vs_main"),
                buffers: &[Vertex::desc(), RoundRectInstance::desc()],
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

        Self { render_pipeline }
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
        let [x, y] = drawing_shared_data.origin;
        let instance = Self {
            // this currently takes in top left
            origin: [area.0[0][0] as f32 - x, area.0[0][1] as f32 - y],
            size: [
                (area.0[1][0] - area.0[0][0]) as f32,
                (area.0[1][1] - area.0[0][1]) as f32,
            ],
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
    // surface: &'a wgpu::Surface<'static>,
    _surface_config: &'a SurfaceConfiguration,
    /// The surface's top left in scene px, for showing part of a larger scene (eg one monitor of several)
    origin: [f32; 2],
    /// Bound in `render_pass`, if one of ours
    pipeline: Option<Pipeline>,
}
#[derive(Clone, Copy, PartialEq, Eq)]
enum Pipeline {
    Rect,
    Image,
}

impl WgpuData {
    /// Frees the images not drawn since the last call; call once a scene was drawn on every surface
    /// (per surface, each monitor's would go when another is drawn)
    pub(super) fn forget_undrawn(&mut self) {
        self.image_cache.forget_undrawn();
    }
}

#[derive(Default)]
pub(super) struct ImageCache {
    /// By image id; the bool is whether this frame drew it
    textures: HashMap<u64, (TextureView, bool)>,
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

impl ImageCache {
    fn get(&mut self, device: &Device, queue: &wgpu::Queue, image: &Image) -> &TextureView {
        let (view, drawn) = self.textures.entry(image.id()).or_insert_with(|| {
            let [width, height] = image.size();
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
            (
                texture.create_view(&wgpu::TextureViewDescriptor::default()),
                false,
            )
        });
        *drawn = true;
        view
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

    /// Binds `pipeline` and the large triangle, unless bound already (each bind costs the driver a state flush)
    fn use_pipeline(&mut self, pipeline: Pipeline) {
        if self.pipeline == Some(pipeline) {
            return;
        }
        self.pipeline = Some(pipeline);
        self.render_pass.set_pipeline(match pipeline {
            Pipeline::Rect => &self.rectangle_renderer.render_pipeline,
            Pipeline::Image => &self.image_renderer.render_pipeline,
        });
        self.render_pass
            .set_vertex_buffer(0, self.vertex_buffer.slice(..));
    }

    fn draw_rect(
        &mut self,
        round_rect: &RoundRect,
        display_area_px: DisplayAreaPx,
        clip: Option<Clip>,
    ) {
        self.use_pipeline(Pipeline::Rect);

        let instance = RoundRectInstance {
            // this currently takes in top left
            origin: self.shift(display_area_px),
            size: [
                display_area_px.size().width as f32,
                display_area_px.size().height as f32,
            ],
            corner_radius: round_rect.corner_radius,
            border_dist: round_rect.border_width,
            // main_color: inner_color.0.map(|c| f32::from(c) / f32::from(u8::MAX)),
            main_color: round_rect.main_color,
            border_color: round_rect.border_color,
            clip: ClipInstance::new(clip, self.origin),
        };
        self.instances.bind(&mut self.render_pass, instance);
        // render_pass
        //     .set_index_buffer(index_buffer.slice(..), wgpu::IndexFormat::Uint32);
        // render_pass.draw_indexed(0..(INDICES.len() as u32), 0, 0..1);
        self.render_pass.draw(0..Vertex::VERTICES.len() as _, 0..1); // 1 bc we only draw 1 rect at a time (which I am not happy about)

        // let mut pb = raqote::PathBuilder::new();
        // pb.rect(
        //     area.0.x.pixels(dt.width()) as f32,
        //     area.0.y.pixels(dt.height()) as f32,
        //     area.size().width.pixels(dt.width()) as f32,
        //     area.size().height.pixels(dt.height()) as f32,
        // );
        // let path = pb.finish();
        // dt.fill(&path, &Source::Solid(color.into()), &DrawOptions::new());
    }

    fn draw_texture(
        &mut self,
        texture_view: &TextureView,
        display_area_px: DisplayAreaPx,
        clip: Option<Clip>,
        opaque: bool,
    ) {
        self.use_pipeline(Pipeline::Image);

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

        /*
        self.render_pass
            .set_pipeline(&self.image_renderer.render_pipeline);

        // set bind group (which holds the image texture)
        {
            let width = image_buffer.width();
            let height = image_buffer.height();

            let texture_size = wgpu::Extent3d {
                width,
                height,
                // All textures are stored as 3D, we represent our 2D texture
                // by setting depth to 1.
                depth_or_array_layers: 1,
            };

            let diffuse_texture = self.device.create_texture(&wgpu::TextureDescriptor {
                size: texture_size,
                mip_level_count: 1, // We'll talk about this a little later
                sample_count: 1,
                dimension: wgpu::TextureDimension::D2,
                // Most images are stored using sRGB, so we need to reflect that here.
                format: wgpu::TextureFormat::Rgba8UnormSrgb,
                // TEXTURE_BINDING tells wgpu that we want to use this texture in shaders
                // COPY_DST means that we want to copy data to this texture
                usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
                label: Some("diffuse_texture"),
                // This is the same as with the SurfaceConfig. It
                // specifies what texture formats can be used to
                // create TextureViews for this texture. The base
                // texture format (Rgba8UnormSrgb in this case) is
                // always supported. Note that using a different
                // texture format is not supported on the WebGL2
                // backend.
                view_formats: &[],
            });

            self.queue.write_texture(
                // Tells wgpu where to copy the pixel data
                wgpu::TexelCopyTextureInfo {
                    texture: &diffuse_texture,
                    mip_level: 0,
                    origin: wgpu::Origin3d::ZERO,
                    aspect: wgpu::TextureAspect::All,
                },
                // The actual pixel data
                image_buffer,
                // The layout of the texture
                wgpu::TexelCopyBufferLayout {
                    offset: 0,
                    bytes_per_row: Some(4 * width),
                    rows_per_image: Some(height),
                },
                texture_size,
            );

            // We don't need to configure the texture view much, so let's
            // let wgpu define it.
            let diffuse_texture_view =
                diffuse_texture.create_view(&wgpu::TextureViewDescriptor::default());
            let diffuse_sampler = self.device.create_sampler(&wgpu::SamplerDescriptor {
                address_mode_u: wgpu::AddressMode::ClampToEdge,
                address_mode_v: wgpu::AddressMode::ClampToEdge,
                address_mode_w: wgpu::AddressMode::ClampToEdge,
                mag_filter: wgpu::FilterMode::Linear,
                min_filter: wgpu::FilterMode::Linear,
                mipmap_filter: wgpu::MipmapFilterMode::Nearest,
                ..Default::default()
            });

            let diffuse_bind_group = self.device.create_bind_group(&wgpu::BindGroupDescriptor {
                layout: &self.image_renderer.image_texture_bind_group_layout,
                entries: &[
                    wgpu::BindGroupEntry {
                        binding: 0,
                        resource: wgpu::BindingResource::TextureView(&diffuse_texture_view),
                    },
                    wgpu::BindGroupEntry {
                        binding: 1,
                        resource: wgpu::BindingResource::Sampler(&diffuse_sampler),
                    },
                ],
                label: Some("diffuse_bind_group"),
            });
            self.render_pass
                .set_bind_group(0, Some(&diffuse_bind_group), &[]);
        }

        // these buffers are how we pass data to the gpu
        // pass in the large triangle
        self.render_pass
            .set_vertex_buffer(0, self.vertex_buffer.slice(..));

        ImageInstance::set_instance_buffer(self, area);

        self.render_pass.draw(0..Vertex::VERTICES.len() as _, 0..1); // 1 bc we only draw 1 image at a time (which I am not happy about)
        */
    }

    fn draw_primitive_element(
        &mut self,
        element: &UIPrimitiveElement,
        display_area_px: DisplayAreaPx,
        clip: Option<Clip>,
    ) {
        match element {
            UIPrimitiveElement::RoundRect(round_rect) => {
                self.draw_rect(round_rect, display_area_px, clip);
            }
            // drawn in batches (`draw_primitive_scene`)
            UIPrimitiveElement::Text(..) | UIPrimitiveElement::CharGrid(_) => {}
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
            // an empty texture is invalid
            UIPrimitiveElement::Image(image) if image.size().contains(&0) => {}
            UIPrimitiveElement::Image(image) => {
                let view = self.image_cache.get(self.device, self.queue, image).clone();
                self.draw_texture(&view, display_area_px, clip, false);
            }
        }
    }

    /// Draws the text batch so far (consecutive text and grid elements' glyphs, each cut by its own bounds)
    fn flush_text(&mut self, batch: &mut Option<Range<u32>>, [width, height]: [u32; 2]) {
        if let Some(instances) = batch.take()
            && !instances.is_empty()
        {
            self.render_pass.set_scissor_rect(0, 0, width, height);
            self.text_renderer.draw(&mut self.render_pass, instances);
            self.pipeline = None;
            profile::add("text draws", 1.0);
        }
    }

    /// Only the elements on the surface (eg not another monitor's), each scissored to its visible part:
    /// the pipelines draw one triangle over the whole surface, so otherwise every element shades every pixel.
    /// Consecutive text and grids are one draw (`TextRenderer::prepare` made their glyphs).
    fn draw_primitive_scene(&mut self, scene: &PrimitiveScene, size: [u32; 2]) {
        let shown = shown_area(self.origin, size);
        let [x, y] = self.origin.map(|coord| coord as i32);
        let mut batch: Option<Range<u32>> = None;
        for (index, (element, display_area_px, clip)) in scene.elements.iter().enumerate() {
            let Some(visible) = visible_area(*display_area_px, *clip, shown) else {
                continue;
            };
            if let UIPrimitiveElement::Text(..) | UIPrimitiveElement::CharGrid(_) = element {
                let instances = self.text_renderer.instances(index);
                batch = Some(batch.map_or(instances.clone(), |batch| batch.start..instances.end));
                continue;
            }
            self.flush_text(&mut batch, size);
            let visible_size = visible.size();
            let [[left, top], _] = visible.0;
            // inside `shown`, so non-negative
            self.render_pass.set_scissor_rect(
                (left - x).cast_unsigned(),
                (top - y).cast_unsigned(),
                visible_size.width,
                visible_size.height,
            );
            self.draw_primitive_element(element, *display_area_px, *clip);
        }
        self.flush_text(&mut batch, size);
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

/// `UIDisplay::draw` didn't draw this time (eg the surface needed reconfiguring)
pub(super) struct Skipped;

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
            size: u64::from(padded_row * height),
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
fn do_pending(device: &Device, queue: &wgpu::Queue, content: &PrimitiveScene) {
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

/// The frame's one pass, cleared to opaque black
fn begin_pass<'encoder>(
    encoder: &'encoder mut wgpu::CommandEncoder,
    view: &TextureView,
    timestamp_writes: Option<wgpu::RenderPassTimestampWrites<'_>>,
) -> wgpu::RenderPass<'encoder> {
    encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
        label: Some("Render Pass"),
        color_attachments: &[Some(wgpu::RenderPassColorAttachment {
            view,
            resolve_target: None,
            ops: wgpu::Operations {
                // I don't really understand the other junk here,
                // but this is the background
                load: wgpu::LoadOp::Clear(wgpu::Color {
                    r: 0.0,
                    g: 0.0,
                    b: 0.0,
                    // if this isn't opaque, weird artifacts appear
                    a: 1.0,
                }),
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
            return Err(Skipped);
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
                // skip this frame and try again later
                return Err(Skipped);
            }
            wgpu::CurrentSurfaceTexture::Outdated | wgpu::CurrentSurfaceTexture::Lost => {
                surface.configure(&wgpu_data.device, &wgpu_data.surface_config);
                return Err(Skipped);
            }
            wgpu::CurrentSurfaceTexture::Validation => {
                log::error!("wgpu surface validation error while acquiring frame");
                return Err(Skipped);
            }
        };
        wgpu_data.profile.add_since("acquire", acquire);
        let copy = Self::render(wgpu_data, &output.texture, content, capture, origin);
        wgpu_data.profile.time("present", || output.present());
        wgpu_data.profile.frame_done();
        // the only surface, so the scene was all drawn
        wgpu_data.forget_undrawn();
        Ok(copy.and_then(|copy| copy.finish(&wgpu_data.device)))
    }

    /// Like `draw`, into `texture` (of the format `wgpu_data` draws in). It is drawn once the GPU gets to it,
    /// so wait for the queue before showing it elsewhere.
    pub(super) fn draw_to(
        wgpu_data: &mut WgpuData,
        texture: &wgpu::Texture,
        content: &PrimitiveScene,
        capture: bool,
        origin: [u32; 2],
    ) -> Option<CapturedFrame> {
        let copy = Self::render(wgpu_data, texture, content, capture, origin);
        copy.and_then(|copy| copy.finish(&wgpu_data.device))
    }

    /// Draws into `texture` and submits it, copying it out if `capture`
    fn render(
        wgpu_data: &mut WgpuData,
        texture: &wgpu::Texture,
        content: &PrimitiveScene,
        capture: bool,
        origin: [u32; 2],
    ) -> Option<FrameCopy> {
        let WgpuData {
            device,
            queue,
            surface_config,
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
        instances.prepare(device, content.elements.len());
        let size = [texture.width(), texture.height()];
        let origin_px = origin;
        let origin = origin.map(|coord| coord as f32);
        text_renderer.prepare(device, queue, content, origin, size);
        let view = texture.create_view(&wgpu::TextureViewDescriptor::default());

        let mut encoder = device.create_command_encoder(&wgpu::CommandEncoderDescriptor {
            label: Some("Render Encoder"),
        });

        {
            let render_pass = begin_pass(
                &mut encoder,
                &view,
                gpu_timer.as_mut().and_then(GpuTimer::begin),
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
                _surface_config: surface_config,
                origin,
                pipeline: None,
            };

            let encode = profile::start();
            drawing_shared_data.draw_primitive_scene(content, size);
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

        // let stride = self.width as i32 * 4;

        // let buffer = self.buffer.get_or_insert_with(|| {
        //     self.pool
        //         .create_buffer(
        //             self.width as i32,
        //             self.height as i32,
        //             stride,
        //             wl_shm::Format::Argb8888,
        //         )
        //         .expect("create buffer")
        //         .0
        // });

        // let canvas = match self.pool.canvas(buffer) {
        //     Some(canvas) => canvas,
        //     None => {
        //         // This should be rare, but if the compositor has not released the previous
        //         // buffer, we need double-buffering.
        //         let (second_buffer, canvas) = self
        //             .pool
        //             .create_buffer(
        //                 self.width as i32,
        //                 self.height as i32,
        //                 stride,
        //                 wl_shm::Format::Argb8888,
        //             )
        //             .expect("create buffer");
        //         *buffer = second_buffer;
        //         canvas
        //     }
        // };

        // // Draw to the window:
        // // FIXME find an actual fix to the height difference
        // if canvas.len() as u32 == 4 * self.width * self.height {
        //     let mut dt = DrawTarget::new(self.width as i32, self.height as i32);
        //     self.root_element
        //         .lock()
        //         .unwrap()
        //         .draw(&mut dt, DisplayArea::FULL, &self.font);
        //     canvas.copy_from_slice(dt.get_data_u8());
        // }

        // // Damage the entire window
        // self.window
        //     .wl_surface()
        //     .damage_buffer(0, 0, self.width as i32, self.height as i32);

        // // Request our next frame
        // self.window
        //     .wl_surface()
        //     .frame(qh, self.window.wl_surface().clone());

        // // Attach and commit to present.
        // buffer
        //     .attach_to(self.window.wl_surface())
        //     .expect("buffer attach");
        // self.window.commit();

        copy
    }
}

// #[cfg(test)]
// mod tests {
//     use wgpu::{DeviceDescriptor, TextureViewDescriptor};

//     use crate::{UIDisplay, ui_element::UIElement};

//     /// https://sotrh.github.io/learn-wgpu/showcase/windowless/#a-triangle-without-a-window
//     /// For using GPU without making a window
//     #[test]
//     fn draw_char_grid() {
//         let instance = wgpu::Instance::new(wgpu::InstanceDescriptor::new_without_display_handle());
//         let adapter = pollster::block_on(instance.request_adapter(&wgpu::RequestAdapterOptions {
//             power_preference: wgpu::PowerPreference::default(),
//             compatible_surface: None,
//             force_fallback_adapter: false,
//         }))
//         .unwrap();
//         let (device, queue) =
//             pollster::block_on(adapter.request_device(&DeviceDescriptor::default())).unwrap();

//         let texture_size = 256u32;

//         let texture_desc = wgpu::TextureDescriptor {
//             size: wgpu::Extent3d {
//                 width: texture_size,
//                 height: texture_size,
//                 depth_or_array_layers: 1,
//             },
//             mip_level_count: 1,
//             sample_count: 1,
//             dimension: wgpu::TextureDimension::D2,
//             format: wgpu::TextureFormat::Rgba8UnormSrgb,
//             usage: wgpu::TextureUsages::COPY_SRC | wgpu::TextureUsages::RENDER_ATTACHMENT,
//             label: None,
//             view_formats: &[],
//         };
//         let texture = device.create_texture(&texture_desc);
//         let texture_view = texture.create_view(&TextureViewDescriptor::default());

//         UIElement::draw(drawing_shared_data, char_grid, area);
//     }
// }
