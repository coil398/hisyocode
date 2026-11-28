# Patched xattr 0.2.3

`xattr` 0.2.3 defines `ENOATTR` as `libc::ENOATTR`.

The current `libc` crate does not define `ENOATTR` on Linux, so that line fails to compile. Linux and Android use `ENODATA` when an extended attribute is missing. macOS, FreeBSD, and NetBSD still provide `ENOATTR`.

`src/sys/mod.rs` selects the constant with `cfg`. The unsupported-platform value stays `0`.
