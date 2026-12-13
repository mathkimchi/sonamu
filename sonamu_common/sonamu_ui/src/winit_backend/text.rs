//! Text and char grids: monospace cells, no shaping. Glyphs are rasterized once into one atlas and drawn as
//! instanced quads, consecutive text elements in one draw.

use super::rendering::{ClipInstance, shown_area, visible_area};
use crate::{
    color::Color,
    display_units::{DisplayAreaPx, ToPx},
    profile,
    text::char_columns,
    ui_element::{CharCellStyle, CharGrid, PrimitiveScene, UIPrimitiveElement, font_size},
};
use etagere::{AllocId, BucketedAtlasAllocator, size2};
use fontdb::{Database, Family, ID, Query, Style, Weight};
use std::{collections::HashMap, ops::Range, sync::Arc};
use swash::{
    CacheKey, FontRef,
    scale::{Render, ScaleContext, Source, StrikeWith, image::Content},
    zeno::{Angle, Format, Transform},
};
use wgpu::{BindGroup, BindGroupLayout, Device, RenderPipeline, TextureFormat, include_wgsl};

/// A text cell's width per font size (what applets measure text with)
const TEXT_CELL_WIDTH: f32 = 0.6;
/// The monospace font the old text renderer (cosmic-text) used, kept if installed
const PREFERRED_MONOSPACE: &str = "Noto Sans Mono";
const ATLAS_START_SIZE: u32 = 2048;
/// It grows up to this (256 MiB), then is cleared when full
const ATLAS_MAX_SIZE: u32 = 8192;
/// Glyphs are rasterized at most this big (px per em), larger ones scaled up (eg magnified text)
const MAX_GLYPH_EM: f32 = 256.0;
/// Renders a glyph not used in this many stays in the atlas when it's full
/// (renders, not frames: each monitor renders the scene)
const KEPT_RENDERS: u64 = 8;
/// The style bits that pick a face (`Fonts::primary`'s index); the others are drawn as lines
const FACE_STYLES: u32 = CharCellStyle::BOLD.0 | CharCellStyle::ITALIC.0;
/// Drawn for chars no font has
const REPLACEMENT: char = '\u{fffd}';
const SOURCES: [Source; 3] = [
    Source::ColorOutline(0),
    Source::ColorBitmap(StrikeWith::BestFit),
    Source::Outline,
];

/// One glyph or solid quad (`text_shader.wgsl`)
#[repr(C)]
#[derive(Copy, Clone, bytemuck::Pod, bytemuck::Zeroable)]
struct GlyphInstance {
    rect: [f32; 4],
    uv: [f32; 4],
    bounds: [f32; 4],
    color: u32,
    kind: u32,
    clip: ClipInstance,
}
impl GlyphInstance {
    const MASK: u32 = 0;
    const COLORED: u32 = 1;
    const SOLID: u32 = 2;
    const ATTRIBS: [wgpu::VertexAttribute; 8] = wgpu::vertex_attr_array![
        0 => Float32x4,
        1 => Float32x4,
        2 => Float32x4,
        3 => Uint32,
        4 => Uint32,
        5 => Float32x2,
        6 => Float32x2,
        7 => Float32,
    ];
}

/// A face's data, parsed by swash when used
struct Font {
    data: Arc<[u8]>,
    offset: u32,
    key: CacheKey,
}
impl Font {
    fn load(db: &Database, id: ID) -> Option<Self> {
        db.with_face_data(id, |data, index| {
            let data: Arc<[u8]> = Arc::from(data);
            let font = FontRef::from_index(&data, index as usize)?;
            let (offset, key) = (font.offset, font.key);
            Some(Self { data, offset, key })
        })?
    }

    fn as_ref(&self) -> FontRef<'_> {
        FontRef {
            data: &self.data,
            offset: self.offset,
            key: self.key,
        }
    }
}

/// The advance of '0' (else ' '), in em
fn cell_advance(font: FontRef<'_>) -> Option<f32> {
    let em = f32::from(font.metrics(&[]).units_per_em.max(1));
    ['0', ' ']
        .map(|c| font.glyph_metrics(&[]).advance_width(font.charmap().map(c)) / em)
        .into_iter()
        .find(|&advance| advance > 0.0)
}

/// A char's glyph in a font
#[derive(Clone, Copy)]
struct CharGlyph {
    /// In `Fonts::loaded`
    font: usize,
    glyph: u16,
    /// In em
    advance: f32,
    /// Style bits its face lacks, drawn synthetic
    synthetic: u32,
}

/// The monospace faces, and others for chars they lack
struct Fonts {
    db: Database,
    loaded: Vec<Font>,
    by_id: HashMap<ID, usize>,
    /// Regular, bold, italic, bold italic (`CharCellStyle` bits 0, 1): the font and the style bits it lacks
    primary: [(usize, u32); 4],
    /// Faces searched for chars the primary lacks, proportional first (as glyphon got Nerd Font icons from
    /// `Symbols Nerd Font`, smaller than `... Mono`'s 1 em ones)
    fallbacks: Vec<ID>,
    /// By char and style bits
    chars: HashMap<(char, u32), Option<CharGlyph>>,
    /// Of the primary regular face, in em
    ascent: f32,
    descent: f32,
    advance: f32,
}
impl Fonts {
    fn new() -> Self {
        let mut db = Database::new();
        db.load_system_fonts();
        if db.faces().any(|face| {
            face.families
                .iter()
                .any(|(name, _)| name == PREFERRED_MONOSPACE)
        }) {
            db.set_monospace_family(PREFERRED_MONOSPACE);
        }
        let mut fonts = Self {
            db,
            loaded: Vec::new(),
            by_id: HashMap::new(),
            primary: [(0, 0); 4],
            fallbacks: Vec::new(),
            chars: HashMap::new(),
            ascent: 0.8,
            descent: 0.2,
            advance: TEXT_CELL_WIDTH,
        };
        let monospace = fonts.db.query(&Query {
            families: &[Family::Monospace],
            ..Default::default()
        });
        let (regular_id, regular) = monospace
            .and_then(|id| Some((id, fonts.font_index(id)?)))
            .unwrap_or_else(|| fonts.embedded());
        let family = fonts
            .db
            .face(regular_id)
            .and_then(|face| face.families.first());
        let family = family.map_or_default(|(name, _)| name.clone());
        log::info!("Monospace font: {family}");

        for bits in 0..4 {
            let bold = bits & CharCellStyle::BOLD.0 != 0;
            let italic = bits & CharCellStyle::ITALIC.0 != 0;
            let styled = fonts
                .db
                .query(&Query {
                    families: &[Family::Name(&family)],
                    weight: if bold { Weight::BOLD } else { Weight::NORMAL },
                    style: if italic { Style::Italic } else { Style::Normal },
                    ..Default::default()
                })
                .filter(|&id| {
                    fonts.db.face(id).is_some_and(|face| {
                        (face.weight.0 >= 600) == bold && (face.style != Style::Normal) == italic
                    })
                })
                .and_then(|id| fonts.font_index(id));
            fonts.primary[bits as usize] = styled.map_or((regular, bits), |font| (font, 0));
        }

        let primary: Vec<_> = fonts.by_id.keys().copied().collect();
        let (mut fallbacks, others): (Vec<_>, Vec<_>) = fonts
            .db
            .faces()
            .filter(|face| !primary.contains(&face.id))
            .partition(|face| !face.monospaced);
        fallbacks.extend(others);
        fonts.fallbacks = fallbacks.into_iter().map(|face| face.id).collect();

        let font = fonts.loaded[regular].as_ref();
        let metrics = font.metrics(&[]);
        let em = f32::from(metrics.units_per_em.max(1));
        let advance = cell_advance(font);
        fonts.ascent = metrics.ascent / em;
        fonts.descent = metrics.descent / em;
        fonts.advance = advance.unwrap_or(TEXT_CELL_WIDTH);
        fonts
    }

    /// The embedded DejaVu Sans Mono, for a system without a monospace font
    fn embedded(&mut self) -> (ID, usize) {
        let source = fontdb::Source::Binary(Arc::new(dejavu::sans_mono::regular()));
        let id = self.db.load_font_source(source).first().copied();
        id.and_then(|id| Some((id, self.font_index(id)?)))
            .expect("the embedded font parses")
    }

    /// Loads face `id` (once)
    fn font_index(&mut self, id: ID) -> Option<usize> {
        if let Some(&index) = self.by_id.get(&id) {
            return Some(index);
        }
        self.loaded.push(Font::load(&self.db, id)?);
        self.by_id.insert(id, self.loaded.len() - 1);
        Some(self.loaded.len() - 1)
    }

    /// `c`'s glyph in `style` (`FACE_STYLES` bits); missing ones are `REPLACEMENT`'s, if any font has it
    fn glyph(&mut self, c: char, style: u32) -> Option<CharGlyph> {
        if let Some(&glyph) = self.chars.get(&(c, style)) {
            return glyph;
        }
        let (font, synthetic) = self.primary[style as usize];
        let found = self.char_glyph(font, c, synthetic).or_else(|| {
            if style != 0 {
                // the regular one's, drawn synthetic
                return self.glyph(c, 0).map(|glyph| CharGlyph {
                    synthetic: style,
                    ..glyph
                });
            }
            self.fallback(c)
                .or_else(|| (c != REPLACEMENT).then(|| self.glyph(REPLACEMENT, 0))?)
        });
        self.chars.insert((c, style), found);
        found
    }

    /// `c`'s glyph in a face other than the primary: loaded ones first, then the rest in `fallbacks` order
    fn fallback(&mut self, c: char) -> Option<CharGlyph> {
        let primary = self.primary.map(|(font, _)| font);
        let loaded = (0..self.loaded.len()).filter(|font| !primary.contains(font));
        if let Some(glyph) = loaded
            .into_iter()
            .find_map(|font| self.char_glyph(font, c, 0))
        {
            return Some(glyph);
        }
        let id = self.fallbacks.iter().copied().find(|&id| {
            !self.by_id.contains_key(&id)
                && self
                    .db
                    .with_face_data(id, |data, index| {
                        FontRef::from_index(data, index as usize)
                            .is_some_and(|font| font.charmap().map(c) != 0)
                    })
                    .unwrap_or(false)
        })?;
        let font = self.font_index(id)?;
        let face = self.db.face(id).and_then(|face| face.families.first());
        log::debug!("Fallback font for {c:?}: {face:?}");
        self.char_glyph(font, c, 0)
    }

    fn char_glyph(&self, font: usize, c: char, synthetic: u32) -> Option<CharGlyph> {
        let font_ref = self.loaded[font].as_ref();
        let glyph = font_ref.charmap().map(c);
        let em = f32::from(font_ref.metrics(&[]).units_per_em.max(1));
        (glyph != 0).then(|| CharGlyph {
            font,
            glyph,
            advance: font_ref.glyph_metrics(&[]).advance_width(glyph) / em,
            synthetic,
        })
    }

    /// The baseline's y for a cell at `top`, `height` high, at `em` px
    fn baseline(&self, top: f32, height: f32, em: f32) -> f32 {
        (top + (height - (self.ascent + self.descent) * em) / 2.0 + self.ascent * em).round()
    }
}

/// A glyph in the atlas
#[derive(Clone, Copy)]
struct AtlasGlyph {
    alloc: AllocId,
    /// Its image's top left in the atlas
    uv: [f32; 2],
    /// swash's placement: from the pen to its top left (up is positive), and its size, at the bucket em
    left: f32,
    top: f32,
    width: f32,
    height: f32,
    colored: bool,
}

/// Font index, glyph, em bucket (px), synthetic style bits
type GlyphKey = (usize, u16, u32, u32);

struct CachedGlyph {
    /// `None`: nothing to draw (eg a space)
    glyph: Option<AtlasGlyph>,
    last_used: u64,
}

/// Rasterized glyphs, packed in one texture
struct Atlas {
    texture: wgpu::Texture,
    allocator: BucketedAtlasAllocator,
    glyphs: HashMap<GlyphKey, CachedGlyph>,
    scale_context: ScaleContext,
    /// Renders prepared so far
    render: u64,
    /// A glyph didn't fit this render, even after evicting
    full: bool,
    /// Glyphs not fitting were logged
    full_logged: bool,
    /// This render's new glyphs
    rasterized: usize,
}
impl Atlas {
    fn new(device: &Device, size: u32) -> Self {
        let texture = device.create_texture(&wgpu::TextureDescriptor {
            label: Some("glyph_atlas"),
            size: wgpu::Extent3d {
                width: size,
                height: size,
                depth_or_array_layers: 1,
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: TextureFormat::Rgba8Unorm,
            usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
            view_formats: &[],
        });
        Self {
            texture,
            allocator: BucketedAtlasAllocator::new(size2(size as i32, size as i32)),
            glyphs: HashMap::new(),
            scale_context: ScaleContext::new(),
            render: 0,
            full: false,
            full_logged: false,
            rasterized: 0,
        }
    }

    /// `key`'s glyph, rasterized and uploaded if new
    fn get(&mut self, queue: &wgpu::Queue, fonts: &Fonts, key: GlyphKey) -> Option<AtlasGlyph> {
        if let Some(cached) = self.glyphs.get_mut(&key) {
            cached.last_used = self.render;
            return cached.glyph;
        }
        if self.full {
            return None;
        }
        let (font, glyph_id, em, synthetic) = key;
        let mut scaler = self
            .scale_context
            .builder(fonts.loaded[font].as_ref())
            .size(em as f32)
            .hint(true)
            .build();
        let mut render = Render::new(&SOURCES);
        render.format(Format::Alpha);
        if synthetic & CharCellStyle::BOLD.0 != 0 {
            render.embolden(em as f32 / 32.0);
        }
        if synthetic & CharCellStyle::ITALIC.0 != 0 {
            render.transform(Some(Transform::skew(
                Angle::from_degrees(12.0),
                Angle::ZERO,
            )));
        }
        let image = render.render(&mut scaler, glyph_id);
        self.rasterized += 1;
        let glyph = match image {
            Some(image) if image.placement.width > 0 && image.placement.height > 0 => {
                Some(self.upload(queue, &image)?)
            }
            _ => None,
        };
        self.glyphs.insert(
            key,
            CachedGlyph {
                glyph,
                last_used: self.render,
            },
        );
        glyph
    }

    /// Puts `image` in the atlas with a clear 1 px border; `None` (and `full`) if it doesn't fit
    fn upload(
        &mut self,
        queue: &wgpu::Queue,
        image: &swash::scale::image::Image,
    ) -> Option<AtlasGlyph> {
        let placement = image.placement;
        let (width, height) = (placement.width as usize, placement.height as usize);
        let size = size2(width as i32 + 2, height as i32 + 2);
        let Some(allocation) = self.allocate(size) else {
            self.full = true;
            return None;
        };
        let colored = image.content == Content::Color;
        let padded_width = width + 2;
        let mut rgba = vec![0u8; padded_width * (height + 2) * 4];
        for y in 0..height {
            for x in 0..width {
                let pixel = if colored {
                    let at = (y * width + x) * 4;
                    [0, 1, 2, 3].map(|channel| image.data[at + channel])
                } else {
                    [255, 255, 255, image.data[y * width + x]]
                };
                let at = ((y + 1) * padded_width + x + 1) * 4;
                rgba[at..at + 4].copy_from_slice(&pixel);
            }
        }
        let [x, y] =
            [allocation.rectangle.min.x, allocation.rectangle.min.y].map(i32::cast_unsigned);
        queue.write_texture(
            wgpu::TexelCopyTextureInfo {
                texture: &self.texture,
                mip_level: 0,
                origin: wgpu::Origin3d { x, y, z: 0 },
                aspect: wgpu::TextureAspect::All,
            },
            &rgba,
            wgpu::TexelCopyBufferLayout {
                offset: 0,
                bytes_per_row: Some(padded_width as u32 * 4),
                rows_per_image: None,
            },
            wgpu::Extent3d {
                width: padded_width as u32,
                height: height as u32 + 2,
                depth_or_array_layers: 1,
            },
        );
        Some(AtlasGlyph {
            alloc: allocation.id,
            uv: [x + 1, y + 1].map(|coord| coord as f32),
            left: placement.left as f32,
            top: placement.top as f32,
            width: width as f32,
            height: height as f32,
            colored,
        })
    }

    /// Room for `size`, evicting glyphs not used lately if needed
    fn allocate(&mut self, size: etagere::Size) -> Option<etagere::Allocation> {
        self.allocator.allocate(size).or_else(|| {
            let render = self.render;
            let allocator = &mut self.allocator;
            self.glyphs.retain(|_, cached| {
                let kept = cached.last_used + KEPT_RENDERS > render;
                if let (false, Some(glyph)) = (kept, cached.glyph) {
                    allocator.deallocate(glyph.alloc);
                }
                kept
            });
            self.allocator.allocate(size)
        })
    }
}

/// Where an element's glyphs go
struct ElementPlace {
    /// Its top left (surface px)
    origin: [f32; 2],
    /// Left, top, right, bottom (surface px): what of it shows
    bounds: [f32; 4],
    clip: ClipInstance,
}

pub(super) struct TextRenderer {
    pipeline: RenderPipeline,
    layout: BindGroupLayout,
    sampler: wgpu::Sampler,
    /// The surface's size, for the vertex shader
    surface: wgpu::Buffer,
    bind_group: BindGroup,
    fonts: Fonts,
    atlas: Atlas,
    /// This render's
    instances: Vec<GlyphInstance>,
    /// Each scene element's in `instances`
    ranges: Vec<Range<u32>>,
    buffer: wgpu::Buffer,
}
impl TextRenderer {
    pub(super) fn new(device: &Device, format: TextureFormat) -> Self {
        let layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("text_bind_group_layout"),
            entries: &[
                wgpu::BindGroupLayoutEntry {
                    binding: 0,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Texture {
                        sample_type: wgpu::TextureSampleType::Float { filterable: true },
                        view_dimension: wgpu::TextureViewDimension::D2,
                        multisampled: false,
                    },
                    count: None,
                },
                wgpu::BindGroupLayoutEntry {
                    binding: 1,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Sampler(wgpu::SamplerBindingType::Filtering),
                    count: None,
                },
                wgpu::BindGroupLayoutEntry {
                    binding: 2,
                    visibility: wgpu::ShaderStages::VERTEX,
                    ty: wgpu::BindingType::Buffer {
                        ty: wgpu::BufferBindingType::Uniform,
                        has_dynamic_offset: false,
                        min_binding_size: None,
                    },
                    count: None,
                },
            ],
        });
        let pipeline_layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("text_pipeline_layout"),
            bind_group_layouts: &[Some(&layout)],
            immediate_size: 0,
        });
        let shader = device.create_shader_module(include_wgsl!("text_shader.wgsl"));
        let pipeline = device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
            label: Some("Text Render Pipeline"),
            layout: Some(&pipeline_layout),
            vertex: wgpu::VertexState {
                module: &shader,
                entry_point: Some("vs_main"),
                buffers: &[wgpu::VertexBufferLayout {
                    array_stride: size_of::<GlyphInstance>() as wgpu::BufferAddress,
                    step_mode: wgpu::VertexStepMode::Instance,
                    attributes: &GlyphInstance::ATTRIBS,
                }],
                compilation_options: wgpu::PipelineCompilationOptions::default(),
            },
            fragment: Some(wgpu::FragmentState {
                module: &shader,
                entry_point: Some("fs_main"),
                targets: &[Some(wgpu::ColorTargetState {
                    format,
                    blend: Some(wgpu::BlendState {
                        color: wgpu::BlendComponent::OVER,
                        alpha: wgpu::BlendComponent::OVER,
                    }),
                    write_mask: wgpu::ColorWrites::ALL,
                })],
                compilation_options: wgpu::PipelineCompilationOptions::default(),
            }),
            primitive: wgpu::PrimitiveState::default(),
            depth_stencil: None,
            multisample: wgpu::MultisampleState::default(),
            multiview_mask: None,
            cache: None,
        });
        let sampler = device.create_sampler(&wgpu::SamplerDescriptor {
            mag_filter: wgpu::FilterMode::Linear,
            min_filter: wgpu::FilterMode::Linear,
            ..Default::default()
        });
        let surface = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("text_surface_size"),
            size: 16,
            usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        let atlas = Atlas::new(
            device,
            ATLAS_START_SIZE.min(device.limits().max_texture_dimension_2d),
        );
        let bind_group = Self::bind_group(device, &layout, &atlas, &sampler, &surface);
        Self {
            pipeline,
            layout,
            sampler,
            surface,
            bind_group,
            fonts: Fonts::new(),
            atlas,
            instances: Vec::new(),
            ranges: Vec::new(),
            buffer: Self::instance_buffer(device, 1 << 16),
        }
    }

    fn bind_group(
        device: &Device,
        layout: &BindGroupLayout,
        atlas: &Atlas,
        sampler: &wgpu::Sampler,
        surface: &wgpu::Buffer,
    ) -> BindGroup {
        let view = atlas
            .texture
            .create_view(&wgpu::TextureViewDescriptor::default());
        device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("text_bind_group"),
            layout,
            entries: &[
                wgpu::BindGroupEntry {
                    binding: 0,
                    resource: wgpu::BindingResource::TextureView(&view),
                },
                wgpu::BindGroupEntry {
                    binding: 1,
                    resource: wgpu::BindingResource::Sampler(sampler),
                },
                wgpu::BindGroupEntry {
                    binding: 2,
                    resource: surface.as_entire_binding(),
                },
            ],
        })
    }

    fn instance_buffer(device: &Device, size: u64) -> wgpu::Buffer {
        device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("glyph_instances"),
            size,
            usage: wgpu::BufferUsages::VERTEX | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        })
    }

    /// Makes the glyphs of `scene`'s text and grids on a surface of `size` at `origin` (its top left in scene
    /// px), and uploads them; before the frame's pass
    pub(super) fn prepare(
        &mut self,
        device: &Device,
        queue: &wgpu::Queue,
        scene: &PrimitiveScene,
        origin: [f32; 2],
        size: [u32; 2],
    ) {
        let start = profile::start();
        self.atlas.render += 1;
        self.atlas.rasterized = 0;
        self.build(queue, scene, origin, size);
        if self.atlas.full {
            // a bigger atlas, or a cleared one, with only this frame's glyphs
            let max = device.limits().max_texture_dimension_2d.min(ATLAS_MAX_SIZE);
            let width = self.atlas.texture.width();
            let atlas_size = if width < max {
                (width * 2).min(max)
            } else {
                width
            };
            log::info!("Glyph atlas full: {atlas_size} px, glyphs made again");
            self.atlas = Atlas {
                render: self.atlas.render,
                full_logged: self.atlas.full_logged,
                ..Atlas::new(device, atlas_size)
            };
            self.bind_group = Self::bind_group(
                device,
                &self.layout,
                &self.atlas,
                &self.sampler,
                &self.surface,
            );
            self.build(queue, scene, origin, size);
            if self.atlas.full && !self.atlas.full_logged {
                log::warn!("Glyph atlas full: glyphs not drawn");
                self.atlas.full_logged = true;
            }
            self.atlas.full = false;
        }

        let bytes: &[u8] = bytemuck::cast_slice(&self.instances);
        if self.buffer.size() < bytes.len() as u64 {
            self.buffer = Self::instance_buffer(device, (bytes.len() as u64).next_power_of_two());
        }
        if !bytes.is_empty() {
            queue.write_buffer(&self.buffer, 0, bytes);
        }
        let [width, height] = size.map(|length| length as f32);
        queue.write_buffer(
            &self.surface,
            0,
            bytemuck::cast_slice(&[width, height, 0.0, 0.0]),
        );
        profile::add("glyphs", self.instances.len() as f64);
        profile::add("rasterized", self.atlas.rasterized as f64);
        profile::add_since("text ms", start);
    }

    /// The instances of `scene`'s elements, in order
    fn build(
        &mut self,
        queue: &wgpu::Queue,
        scene: &PrimitiveScene,
        origin: [f32; 2],
        size: [u32; 2],
    ) {
        self.instances.clear();
        self.ranges.clear();
        let shown = shown_area(origin, size);
        for (element, area, clip) in &scene.elements {
            let start = self.instances.len() as u32;
            if let UIPrimitiveElement::Text(..) | UIPrimitiveElement::CharGrid(_) = element
                && let Some(visible) = visible_area(*area, *clip, shown)
            {
                let place = ElementPlace {
                    origin: [
                        area.0[0][0] as f32 - origin[0],
                        area.0[0][1] as f32 - origin[1],
                    ],
                    bounds: surface_rect(visible, origin),
                    clip: ClipInstance::new(*clip, origin),
                };
                match element {
                    UIPrimitiveElement::Text(spans, scale) => {
                        self.text(queue, spans, *scale, &place);
                    }
                    UIPrimitiveElement::CharGrid(grid) => self.grid(queue, grid, *area, &place),
                    _ => {}
                }
            }
            self.ranges.push(start..self.instances.len() as u32);
        }
    }

    fn text(
        &mut self,
        queue: &wgpu::Queue,
        spans: &[crate::text::Span],
        scale: f32,
        place: &ElementPlace,
    ) {
        let cell = [font_size() * TEXT_CELL_WIDTH * scale, font_size() * scale];
        let [left, top, right, bottom] = place.bounds;
        for placed in crate::text::place(spans) {
            let x = place.origin[0] + placed.column as f32 * cell[0];
            let y = place.origin[1] + placed.row as f32 * cell[1];
            // glyphs may overhang their cells a bit
            if y - cell[1] > bottom {
                break;
            }
            if x > right + cell[0]
                || x + (placed.columns + 1) as f32 * cell[0] < left
                || y + 2.0 * cell[1] < top
            {
                continue;
            }
            let style = placed.style;
            self.glyph(
                queue,
                placed.character,
                style,
                placed.color,
                [x, y],
                cell,
                placed.columns,
                place,
            );
            let [x, y] = [x.round(), y.round()];
            if style.contains(CharCellStyle::CURSOR_LINE) {
                let width = (cell[0] / 8.0).round().max(1.0);
                self.solid([x, y, width, cell[1].round()], placed.color, place);
            }
            if style.contains(CharCellStyle::UNDERLINE) {
                let width = (x + placed.columns as f32 * cell[0]).round() - x;
                self.underline([x, y, width], cell, placed.color, place);
            }
        }
    }

    fn grid(
        &mut self,
        queue: &wgpu::Queue,
        grid: &CharGrid,
        area: DisplayAreaPx,
        place: &ElementPlace,
    ) {
        let (columns, rows) = (grid.width(), grid.height());
        if columns == 0 || rows == 0 {
            return;
        }
        let size = area.size();
        let cell = [
            size.width as f32 / columns as f32,
            size.height as f32 / rows as f32,
        ];
        let [left, top, right, bottom] = place.bounds;
        // the cells that show (one more each way: wide chars and overhangs)
        let shown = |low: f32, high: f32, axis: usize, count: usize| {
            let first = ((low - place.origin[axis]) / cell[axis]).floor() - 1.0;
            let last = ((high - place.origin[axis]) / cell[axis]).ceil() + 1.0;
            (first.to_px() as usize)..(last.to_px() as usize).min(count)
        };
        let (shown_rows, shown_columns) =
            (shown(top, bottom, 1, rows), shown(left, right, 0, columns));
        let edge =
            |index: usize, axis: usize| (place.origin[axis] + index as f32 * cell[axis]).round();
        let cells = || {
            shown_rows.clone().flat_map(|row| {
                shown_columns
                    .clone()
                    .map(move |column| (row, column, grid.get_char(row, column)))
            })
        };

        // one quad per run of a row's cells with the same bg
        for row in shown_rows.clone() {
            let mut column = shown_columns.start;
            while column < shown_columns.end {
                let bg = grid.get_char(row, column).bg;
                let start = column;
                while column < shown_columns.end && grid.get_char(row, column).bg == bg {
                    column += 1;
                }
                if bg.0[3] > 0 {
                    let [x, y] = [edge(start, 0), edge(row, 1)];
                    let rect = [x, y, edge(column, 0) - x, edge(row + 1, 1) - y];
                    self.solid(rect, bg, place);
                }
            }
        }
        for (row, column, char_cell) in cells() {
            let style = char_cell.style;
            let [x, y] = [edge(column, 0), edge(row, 1)];
            let character = char::from_u32(char_cell.character).unwrap_or(REPLACEMENT);
            let wide = char_columns(character);
            if character != ' ' && wide > 0 {
                let cell_origin = [
                    place.origin[0] + column as f32 * cell[0],
                    place.origin[1] + row as f32 * cell[1],
                ];
                self.glyph(
                    queue,
                    character,
                    style,
                    char_cell.fg,
                    cell_origin,
                    cell,
                    wide,
                    place,
                );
            }
            let height = edge(row + 1, 1) - y;
            if style.contains(CharCellStyle::CURSOR_LINE) {
                self.solid(
                    [x, y, (cell[0] / 8.0).round().max(1.0), height],
                    char_cell.fg,
                    place,
                );
            }
            if style.contains(CharCellStyle::UNDERLINE) {
                let width = edge(column + 1, 0) - x;
                self.underline([x, y, width], cell, char_cell.fg, place);
            }
        }
    }

    /// A line under the cells at `[x, y]` (surface px), `width` wide
    fn underline(
        &mut self,
        [x, y, width]: [f32; 3],
        cell: [f32; 2],
        color: Color,
        place: &ElementPlace,
    ) {
        let em = cell[0] / self.fonts.advance;
        let baseline = self.fonts.baseline(y, cell[1], em);
        let thickness = (em / 14.0).round().max(1.0);
        self.solid([x, baseline + 1.0, width, thickness], color, place);
    }

    /// `c`'s glyph in a cell at `[x, y]` (surface px), centered in its `columns` cells if narrower
    #[expect(
        clippy::too_many_arguments,
        reason = "a cell's glyph and where it goes"
    )]
    fn glyph(
        &mut self,
        queue: &wgpu::Queue,
        c: char,
        style: CharCellStyle,
        color: Color,
        [x, y]: [f32; 2],
        cell: [f32; 2],
        columns: usize,
        place: &ElementPlace,
    ) {
        let Some(char_glyph) = self.fonts.glyph(c, style.0 & FACE_STYLES) else {
            return;
        };
        // the font's advance fills the cell
        let em = cell[0] / self.fonts.advance;
        let bucket = em.round().clamp(1.0, MAX_GLYPH_EM);
        let key = (
            char_glyph.font,
            char_glyph.glyph,
            bucket.to_px(),
            char_glyph.synthetic,
        );
        let Some(glyph) = self.atlas.get(queue, &self.fonts, key) else {
            return;
        };
        let scale = em / bucket;
        let span = columns as f32 * cell[0];
        let pen = (x + ((span - char_glyph.advance * em) / 2.0).max(0.0)).round();
        let baseline = self.fonts.baseline(y, cell[1], em);
        self.instances.push(GlyphInstance {
            rect: [
                pen + glyph.left * scale,
                baseline - glyph.top * scale,
                glyph.width * scale,
                glyph.height * scale,
            ],
            uv: [glyph.uv[0], glyph.uv[1], glyph.width, glyph.height],
            bounds: place.bounds,
            color: u32::from_le_bytes(color.0),
            kind: if glyph.colored {
                GlyphInstance::COLORED
            } else {
                GlyphInstance::MASK
            },
            clip: place.clip,
        });
    }

    /// A filled `rect` (x, y, width, height in surface px)
    fn solid(&mut self, rect: [f32; 4], color: Color, place: &ElementPlace) {
        self.instances.push(GlyphInstance {
            rect,
            uv: [0.0; 4],
            bounds: place.bounds,
            color: u32::from_le_bytes(color.0),
            kind: GlyphInstance::SOLID,
            clip: place.clip,
        });
    }

    /// Element `index`'s instances (from `prepare`)
    pub(super) fn instances(&self, index: usize) -> Range<u32> {
        self.ranges.get(index).cloned().unwrap_or_default()
    }

    /// Draws `instances` (consecutive elements' from `instances`)
    pub(super) fn draw(&self, render_pass: &mut wgpu::RenderPass, instances: Range<u32>) {
        render_pass.set_pipeline(&self.pipeline);
        render_pass.set_bind_group(0, Some(&self.bind_group), &[]);
        render_pass.set_vertex_buffer(0, self.buffer.slice(..));
        render_pass.draw(0..6, instances);
    }
}

/// `area` (scene px) as left, top, right, bottom on the surface at `origin`
fn surface_rect(area: DisplayAreaPx, origin: [f32; 2]) -> [f32; 4] {
    let [[left, top], [right, bottom]] = area.0;
    [
        left as f32 - origin[0],
        top as f32 - origin[1],
        right as f32 - origin[0],
        bottom as f32 - origin[1],
    ]
}
