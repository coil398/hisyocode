# Patched GPUI 0.2.2

This directory contains the crates.io source of GPUI 0.2.2. The Windows backend
translates `VK_PROCESSKEY` directly through IMM, before application key dispatch.
For a combined `GCS_RESULTSTR | GCS_COMPSTR` message it commits the result first,
then marks the new composition.
