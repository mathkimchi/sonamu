# Efficiency and performance: handoff (#120, #34, #38)

Written 2026-12-12 after the whole-codebase pass (`874c966..2ad0a450`). Nothing below is measured: it is from reading the render path. Step 0 comes first for that reason.

## Where things stand

- Render path: runner `redraw_ui` (`sonamu_sar/src/runner.rs`) → `PrimitiveScene` (flat list) → `sonamu_ui/src/winit_backend/rendering.rs` (`draw_primitive_scene`, one pass, `LoadOp::Clear`) → window (`winit_impls.rs`) or DRM (`drm.rs`: `draw`, `draw_outputs`, `vblank`). Docs: `sonamu_common/sonamu_ui/CLAUDE.md`.
- Already there: equal surfaces aren't published (`flush_changed`); layout reused while content is unchanged (`SceneLayout`); client textures reused per commit, only damage uploaded; hidden tiles suspended; text and grids are one instanced draw from a glyph atlas; all instances in one buffer (`Instances`).
- **#38 (Vulkan for dmabuf): done** by #136 and #60 (`sonamu_ui/src/dmabuf.rs`, `sonamu_sar/src/smithay/dmabuf.rs`): client dmabufs are imported as `VkImage`s through wgpu's Vulkan hal, scanout buffers are drawn into directly. Can be closed. Left over (steps 6, 7): the client's buffer is copied GPU→GPU into Sonamu's texture instead of sampled, and there is no direct scanout.
- **#34 (instanced rendering): partly done.** Flat list: done. Text: instanced and batched. Rects and images: still one draw call and one `set_scissor_rect` per element (`draw_rect`, `draw_texture`: "1 bc we only draw 1 rect at a time (which I am not happy about)"). Occlusion culling, reordering, tile binning: not done, not recommended (see "Not worth doing").
- **#120 (partial redraws): not done.** Recommended as the last step, after the cheaper wins.

## Plan, in order

0. **Measure first** (user's laptop, DRM, release build). `SONAMU_PROFILE=1` (runner `fetch`/`layout`/`fill`/`redraw`, renderer `encode`/`render`/`present`/`gpu`), `powertop`, and frames per second in four cases: idle; pointer moving; typing in a terminal; a video playing. Record the numbers in this file. Every later step is judged against them; drop a step whose cost doesn't show.
1. **Per-monitor skip** (DRM). `DrmDisplay::draw` marks every output dirty for any new scene. Mark only outputs where an element intersecting the output differs from the last scene drawn there. Needs element equality: `PartialEq` for rects/text/grids, identity + generation for textures (`TextureElement`) and images. No persistent buffer, so no stale pixels. Unit-testable (scene pairs → dirty set). Also the base for step 5.
2. **Pointer motion without a full redraw** (DRM). Today the cursor is a scene element, so motion redraws all monitors. (a) minimum: motion dirties only the monitors under the old and new cursor; (b) real fix: a hardware cursor plane (smithay `DrmSurface` cursor plane / legacy `set_cursor2` + `move_cursor`), software cursor as fallback (no plane, cursor too big, software brightness overlay on, capture including the cursor). Needs hardware to verify.
3. **Batch rects** (#34's remainder). `RoundRectInstance` already carries a `ClipInstance`; cut each quad to its visible area in the shader as `text_shader.wgsl` does, drop the per-element scissor, and draw consecutive rects as one instanced draw (like `flush_text`). Images: batch only consecutive draws of the same texture (rare); leave otherwise. Check: `cmp` screenshots before/after in the headless setup (`.claude/TESTING.md`), `text draws`-style counter for rect draws in the profile.
4. **Fewer wake-ups.** `ClientHandle::get_treeview()` acks on every read (~40 sites in `node_tree.rs`), waking the client's thread. Put an `unread` flag in `SharedState` (as `project_host::Host` does) and ack only unread publishes. First give the root an animation tick like `AppletContext::animate` (`ANIMATION_TICK`), because zoom animations lean on the spurious acks today (`RootNodeApplet::after_batch`). Verify zoom in/out, fling, edge drag live.
5. **Sub-frame damage** (#120 proper), DRM only. Damage = union of changed elements' areas from step 1's diff, old and new. Draw with a scissor on the scanout buffer using its age (`GbmBufferedSurface::next_buffer`): age 0 or unknown → full; else union of the last `age` frames' damage. Full damage for: zoom-out and swipe animations, software brightness, capture, output mode/layout change. The window backend keeps full redraws (no buffer age; dev only). Risk is stale pixels, invisible to unit tests: add `SONAMU_DEBUG_DAMAGE=1` drawing the damage rect, and a debug mode that full-redraws every Nth frame and compares.
6. **Direct scanout** of a fullscreen opaque client dmabuf whose format/modifier the primary plane takes: no composite at all for video and games. Fallback to compositing when anything is above it (layers, cursor without a plane, notifications).
7. **Sample client dmabufs instead of copying** (rest of #38): keep the imported `VkImage` as the surface's texture until the next commit. Saves a full-surface GPU copy per commit; costs holding the client's buffer and losing lazy mipmaps for zoom-out (copy on demand there).

Smaller items found on the way (independent, any time): DRM `draw_outputs` clones/pushes the cursor and brightness rects into the scene per draw; `Controls::run` spawns a thread per hub action; the file manager reads a whole file on every hover; `write_text` spawns a thread per selection send; session save already skips unchanged trees (keep it that way).

## Not worth doing (from #34)

Overdraw culling, reordering non-overlapping elements, tile binning, the BVH fragment shader: a compositor scene is tens to hundreds of opaque quads; the GPU pass is already small next to the cost of producing and flipping a frame at all. Revisit only if step 0 shows `gpu` time dominating at 4K on the iGPU.

## Decisions for the user

- Order above, or straight to #120?
- Decided (2026-12-12): hardware cursor with a per-monitor software fallback, as wlroots/smithay/mutter do; the user must see no difference. So a monitor uses the software cursor (today's path, unchanged) whenever the plane can't show exactly the same thing: software brightness below 1 on it (the overlay must dim the cursor), no cursor plane or the image is over the plane's size/format, and frames drawn for a capture (the cursor stays in captured frames as today). Switching between the two happens on a frame boundary so the cursor is never shown twice or missing.
- Step 7 trades memory/latency for copies; only with step 0's numbers.
- #34 and #38 are closed (user, 2026-12-12); steps 3, 6, 7 carry what was left of them.

## Constraints for the next session

- Steps 2, 5, 6, 7 can't be verified headless (window backend, no planes, no buffer age): do them only with the user at the machine, or behind an env switch defaulting off.
- Steps 1, 3 and the `SharedState` flag of 4 are unit/headless-testable and can be done autonomously.
- Related open items (key repeat, pluck while saving, ...) are not in this plan: see the decisions list from the pass (scratchpad `DECISIONS.md` of session `3618219a`, temporary; ask the user for it or for what they kept).
- Subagents: not Fable without permission (`~/.claude/CLAUDE.md`).
