# enzim-accesskit

An independently maintained enzUI fork of [accesskit](https://github.com/AccessKit/accesskit).

Ordered AT-SPI adapter lifecycle, text providers, editable text and the winit provider bridge.

The canonical repository is [enz1m/enzim-accesskit](https://github.com/enz1m/enzim-accesskit).
Upstream crate names, history and license notices are retained.

```sh
git clone --branch enzim https://github.com/enz1m/enzim-accesskit.git
cd enzim-accesskit
```

See [FORK.md](FORK.md) for the base and patch list,
[VALIDATION.md](VALIDATION.md) for checks. The
[upstream README](README.upstream.md) is retained.

The workspace pins the zbus and winit forks. Cargo consumers must repeat the
root patches documented in [FORK.md] because dependency patch tables do not
propagate.
