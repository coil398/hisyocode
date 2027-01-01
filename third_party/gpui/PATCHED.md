# Patched GPUI 0.2.2

This directory contains the crates.io source of GPUI 0.2.2. The Windows backend
translates `VK_PROCESSKEY` directly through IMM, before application key dispatch.
For a combined `GCS_RESULTSTR | GCS_COMPSTR` message it commits the result first,
then marks the new composition.

Image tiles stay in the window's sprite atlas while the current frame or a fading
surface can still present them. The window releases them after the last use.

The macOS renderer allocates its path intermediate textures only while drawing a scene with paths,
and releases them on path-free frames to avoid holding full-window render textures unnecessarily.

Frame, scene, dispatch, and text-layout buffers and the bounds tree release oversized capacity
when usage drops below the shrink threshold. The layout tree and element arena wait for 60
consecutive clears at low usage. Layout bounds and computed-layout buffers can shrink on each clear.

`Window::dispatch_scroll_wheel` sends synthetic wheel input through the normal event dispatcher
for the scroll benchmark.

Foreground tasks spawned through `App`, `AsyncApp`, and `AsyncWindowContext` wait to poll while the
application cell is borrowed and resume when that borrow is released.

Shaped and wrapped lines keep two decoration runs inline instead of thirty-two, so each shaped line is a few hundred bytes instead of about 3 KB.

Div style composition merges only the text properties explicitly set by each refinement, preserving the other text properties from the base style during hover, focus, active, and drag state changes.

`TextSystem::layout_line` resolves the font of every run and only merges adjacent runs that share both the font and the decoration, so a monospace span keeps its font on a single shaped line.

`Image::to_image_data` converts SVG raster output from premultiplied RGBA to
straight-alpha BGRA before creating a render image.

Tooltips for hovered `div` elements are placed 4px below the owner's bounds, or above them when they do not fit in the window. When neither placement fits, and for `InteractiveText`, tooltips use the cursor position.
Pressing a mouse button cancels a tooltip that is still waiting to appear, so it does not cover the menu that the press opens.

The `image` dependency enables only the formats the app displays (BMP, GIF, ICO, JPEG, PNG, TIFF, and WebP),
which leaves the AVIF encoder and the EXR, HDR, and other decoders out of the binary.

`Window::clear_debug_bounds` (test support) drops the recorded debug selectors, so a full redraw reports only the elements it paints.

`Window::painted_quads` (test support) lists the bounds and corner radii of the quads in the last drawn frame, so a test can check that a quad is visible and not only laid out.
