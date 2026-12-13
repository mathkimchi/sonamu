# UI kit (`sonamu_sttk::ui`)

For applets building `UITree`s by hand (absolute `Style`s). `UITree::with_pointer()` for clickables.

## Consistency

Every native applet looks and behaves alike: same shades, metrics, input handling. Reuse what's here; logic two applets share belongs here, not copied or reached from another applet's module.

## Parts

- Metrics: `row_height()` (font + 14; every list), `compact_row_height()` (font + 10; bar popup lines), `PAD` (also lists' left inset), `INDENT` (per tree level), `POPUP_PAD` (inside menus and popups).
- Backgrounds (from `&Palette`, translucent `with_opacity`: setting `opacity`, mirrored as `settings::alpha()`): `bg` (applet), `panel_bg` (panel, list), `raised_bg` (bars, hover, unfocused selection), `selected_bg`, `guide` (lines, frames), `popup_bg` (menus, popups; opaque). Text is the palette's.
- Clickable rows and cells light up under the pointer (`raised_bg`).
- Keys: `step` (Up/Down in a list: stops at the ends), `page`.
- Input: `BTN_LEFT`/`BTN_RIGHT`/`BTN_MIDDLE` (from `sonamu_ui::ui_event`, also the runner's), `dragged(from, at)`, `DOUBLE_CLICK`; `ScrollSteps` turns mouse scrolls into steps, one item or line each (use for every mouse scroll).
- Every scrolled list shows a scrollbar: `scrollbar` (`scrollbar_x` for the right pad), `grid_scrollbar` for char grids; bar popups via `ScrollList::bar`.
- Text: `text`, `spans`; widths (monospace estimate, Nerd Font icons 2 columns): `char_width`, `columns`, `text_width`; text breaks at `\n`, so outside text (file names, notifications) goes through `one_line`; place with `Rows::text`, `Rows::style` or `inset`. `icon`: an image in a Nerd Font icon's place (`ICON_COLUMNS` with its space). `rect`, `frame` (`Bordered`).
- Scroll state stays clamped (`max_scroll`), also on resize and content changes; PageUp/PageDown move `page(shown)`.
- `Rows { top, height, scroll }`: same indices for drawing (`row`, `style`, `top_of`, `text`) and clicking (`row_at`: may be past the last row, filter by count; `within`). Scrolling: `fitting`, `scroll_to`, `max_scroll`. Header: `Rows::with_height(0.0, h).row(0, ..)`.
- Form fields (`fields`): `TextInput`, every one-line text typed (settings, renames, filters, url bar, paths, launcher search, hub/buffer-line prompt): `new`, `selected` (all selected: typing replaces it, Backspace clears it, arrows keep it; renames, the url bar), `handle_key` → `Edit` (`Moved`: cursor only), `set`, `insert`; drawn with `element`, `element_within(columns)` (cuts its start to keep the cursor shown) or `spans` (after a label); char grids draw it themselves (`cursor_chars`). `toggle`, `choice` + `cycle`, `swatch`. Text ones are `UIElement`s placed with `Rows::text`.
  - Numbers: `step_size`, `stepped`, `slider` (`slider_fraction` / `slider_value`). Colors: `color_picker::ColorPicker` (HSV square image + hue strip; `press`/`drag`/`release`, `handle_key` → `PickerKey`), `hsv_color` / `color_hsv`. Paths: `path_input::PathInput` (a `TextInput` path with Tab completion: `directory` / `file`, `path()`, `handle_key` → `PathKey`, `spans`; `tilde`, `expand`; Left/Right move its cursor unless the caller takes them first, eg the file chooser's grid), used by the group overview's directory. Files: `file_chooser::FileChooser`, a popup (`draw` into an area, `handle_key` / `handle_mouse` → `Chosen`) with a `PathInput` over a grid of its options, images as thumbnails (decoded once, on the applet's thread).
- Trees (`tree_list`): `TreeList<Id>` keeps selection (by id), scroll, hover; applets pass flattened `TreeRow`s (depth, `lead` (not underlined), `icon` (an image before the text), text, color, `expander`, `dim`, `underline`, `mark`, `cut`: room kept at the right) and own data and collapse. `handle_key` (Up/Down, PageUp/PageDown, Left/Right collapse/expand or parent/first child, Enter, `numbers`: `1`-`8` child, `9` last child, `0` parent) and `handle_mouse` (hover, wheel, press: expander toggles, the selected row opens, else selects; `draggable()`: a press selects, its release opens the row it was already on, a drag dims its row and marks the drop → `Drop { dragged, onto, zone }`) → `TreeAction`; `draw` into a `TreeArea`; `DropZone::at` and `drop_marker` (also the world treeview's); `set_selected` for selection kept elsewhere (the world focus). `target` is the depth-only move traversal also uses.
- Char grids (hub, man page, buffer line): `fill_row`, `put`. Status bar popups: `status_bar/widgets.rs`, text helpers (`cut`, `justified`) in `status_bar/mod.rs`.
