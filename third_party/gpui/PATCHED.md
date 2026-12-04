# Patched GPUI 0.2.2

This directory contains the crates.io source of GPUI 0.2.2. The Windows backend
translates `VK_PROCESSKEY` directly through IMM, before application key dispatch.
For a combined `GCS_RESULTSTR | GCS_COMPSTR` message it commits the result first,
then marks the new composition.

The macOS renderer allocates its path intermediate textures only while drawing a scene with paths,
and releases them on path-free frames to avoid holding full-window render textures unnecessarily.

Frame, scene, dispatch, text-layout, bounds-tree, and layout-engine storage releases oversized retained capacity
after a frame uses substantially less memory; the element arena releases unused chunks after clear.

Shaped and wrapped lines keep two decoration runs inline instead of thirty-two, so each shaped line is a few hundred bytes instead of about 3 KB.
