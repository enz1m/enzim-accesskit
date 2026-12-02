# Validation

Run adapter registry tests and peer-to-peer D-Bus tests under both supported
runtimes. Check that the winit bridge builds with both Linux windowing backends.

```sh
cargo +1.95.0 test --locked -p accesskit_atspi_common --lib adapter_registry
cargo +1.95.0 test --locked -p accesskit_unix --no-default-features --features tokio --lib virtual_text
cargo +1.95.0 test --locked -p accesskit_unix --lib virtual_text
cargo +1.95.0 check --locked -p accesskit_winit --no-default-features --features accesskit_unix,tokio,rwh_06,winit/wayland,winit/x11
```
