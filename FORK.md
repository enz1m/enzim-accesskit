# Fork provenance

- Upstream: https://github.com/AccessKit/accesskit
- Base: `c88605b96d04431f9c3c792464a0f2f253480e94`, with upstream `main`
  merged in through `0977e030f2c162d52ec844335a5ea454b2cb4326`
  (accesskit 0.25, accesskit_winit 0.34, accesskit_unix 0.24).
  Upstream history is merged, never rebased.
- Branch: `enzim`; crate names and upstream ancestry are unchanged.
- License: Per-package upstream licenses. Upstream license files and notices are retained.

## Changes

- Keep AT-SPI adapter registrations ordered and withdraw their interfaces on removal.
- Expose AT-SPI relations, busy, disabled and expansion states, and editable text.
- Bind virtual text providers to a window's adapter, tree, and node, and preserve
  refusal classes over D-Bus.
- Match the zbus executor to the selected runtime and encode cache signal
  arguments as AT-SPI structs.

The three source archives record the same upstream commit. `accesskit_winit`
remains Apache-2.0; the common and Unix packages retain MIT OR Apache-2.0.
`LICENSE.chromium` and all existing notices are preserved.

## Dependency routing

The standalone workspace uses root patches for winit and the matching zbus,
zbus_macros, zbus_names, zvariant, zvariant_derive and zvariant_utils sources.
These zbus crates must resolve together to preserve their shared public types. Consumers must copy the `[patch.crates-io]` entries from this repository's
Cargo.toml into their own workspace root to select the same sources. The Unix
adapter retains its upstream async-io default; products select Tokio explicitly.

Use the same Git source for the `accesskit` and `accesskit_consumer` crates
when consuming these adapters. Their public tree types must not be mixed with
registry copies. All three adapter crates and these two common crates can be
patched to this repository at the same revision.
