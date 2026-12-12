# Efficiency: what's left (#120)

Done 2026-12-12 (see `sonamu_common/sonamu_ui/CLAUDE.md`): per-monitor skip and cursor-only redraws (DRM), batched rects, acks only on unread publishes (root ticks while zooming), partial redraws by buffer age (default; damage regions, clients' damage), smaller items (hub controls' worker, file manager's preview sniff).

All of the following need the user's laptop (DRM, release build):

1. **Measure**: `SONAMU_PROFILE=1`, `powertop`, fps: idle, pointer moving, typing in a terminal, video. Before (`git checkout 3f2f0066`) and now; with and without `SONAMU_DAMAGE=0` (`partial` counts partial frames).
2. **Verify live**: zoom in/out, fling, edge drag (root's `ANIMATION_TICK`); a second monitor stays right while the other changes; capture (screenshot) works; brightness slider; `SONAMU_DEBUG_DAMAGE=1` outlines look right and no stale pixels (VT switch, hotplug, layout change, typing in a terminal: only the changed lines outlined).
3. **Hardware cursor** (decided: per-monitor software fallback wherever it would look different: software brightness below 1, no plane or image too big, frames drawn for a capture; switch on a frame boundary). `GbmBufferedSurface::queue_buffer` commits the primary plane only: needs the cursor plane in the same atomic commit (smithay `DrmSurface` planes, or `DrmCompositor`), or legacy `set_cursor2`/`move_cursor` if the driver allows them beside atomic.
4. **Direct scanout** of a fullscreen opaque client dmabuf the primary plane takes; same plane-commit work as 3.
5. **Sample client dmabufs instead of copying** (keep the imported `VkImage` until the next commit): only if 1 shows the copy matters; costs holding the client's buffer and lazy mipmaps for zoom-out.
