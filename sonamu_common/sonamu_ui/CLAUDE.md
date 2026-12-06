# Rendering (`sonamu_ui`)

Used by the runner (sar).

- `TextCache` (`rendering.rs`): shaped buffers by (text, size); `Family::Monospace` resolved to a name once (scanning all fonts per word was the main CPU cost).
- Elements are scissored to their clip (`draw_primitive_scene`); `Clip` keeps the pane's rounded rect apart from the cut `area`. `DisplayAreaPx` is signed. Text is only cut to rects.
- Layout: `SceneLayout` lays out a `UITree` with subsurfaces left as holes, `fill`ed per frame; the runner reuses it while the content (minus the root's and bar's trees, fetched only on their `Damage`) is unchanged, so a client's commit doesn't lay out everything again.
- Colors are sRGB everywhere (shaders decode).
- Hidden tiles get no frame callbacks (`Suspended`). Surface textures cached per commit (`TextureCache`), drawn from level 0; their mipmaps are made the first time one's drawn small (`mipmaps::Lazy`, eg zoom-out), not per commit. linux-dmabuf imported as `VkImage` (`smithay/dmabuf.rs`, `sonamu_ui::dmabuf`). `Xrgb8888` (shm or dmabuf) shares `Argb8888`'s texture format; `TextureElement::opaque` makes the image shader ignore its X byte (Xwayland leaves it 0: see-through).
- Per frame, no GPU buffer per element: instances go in one buffer (`Instances`), text renderers are reused (`TextRenderers`, one per text and monitor; unchanged text isn't prepared again, so the atlas is only trimmed every `ATLAS_TRIMMED_EVERY` frames, which re-prepare all), char grids uploaded once while unchanged (`CharGridCache`). Images and grids not drawn are freed (text after `TEXT_KEPT_SCENES`) once a scene was drawn on every surface (`forget_undrawn`; DRM: when the next scene comes, unless every monitor skipped the last one), not per monitor.
- Profiling (`profile.rs`): `SONAMU_PROFILE=1` logs per-frame p50/p99/max every 2 s for the runner (`fetch`, `layout`, `fill`, `redraw`) and renderer (`acquire`, `encode`, `shape`/`shapes`, `prepare`/`prepares`, `texts`, `render`, `present`, DRM `gpu wait`; `gpu`: pass time from timestamp queries). Off: no clock reads (`profile::start()` is `None`), no timestamp feature. Measure in release.
