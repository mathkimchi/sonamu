# Rendering (`sonamu_ui`)

Used by the runner (sar).

- `TextCache` (`rendering.rs`): shaped buffers by (text, size); `Family::Monospace` resolved to a name once (scanning all fonts per word was the main CPU cost).
- Elements are scissored to their clip (`draw_primitive_scene`); `Clip` keeps the pane's rounded rect apart from the cut `area`. `DisplayAreaPx` is signed. Text is only cut to rects.
- Colors are sRGB everywhere (shaders decode).
- Hidden tiles get no frame callbacks (`Suspended`). Surface textures cached per commit (`TextureCache`). linux-dmabuf imported as `VkImage` (`smithay/dmabuf.rs`, `sonamu_ui::dmabuf`). `Xrgb8888` (shm or dmabuf) shares `Argb8888`'s texture format; `TextureElement::opaque` makes the image shader ignore its X byte (Xwayland leaves it 0: see-through).
- Per frame, no GPU buffer per element: instances go in one buffer (`Instances`), text renderers are reused (`WgpuData::text_renderers`, one per text), char grids uploaded once while unchanged (`CharGridCache`). Images and grids not drawn are freed (text after `TEXT_KEPT_SCENES`) once a scene was drawn on every surface (`forget_undrawn`; DRM: when the next scene comes, unless every monitor skipped the last one), not per monitor. `atlas.trim()` after each frame.
