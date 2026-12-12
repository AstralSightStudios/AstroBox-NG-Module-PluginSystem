# Bundled interpreter releases

These are unmodified upstream WASI Preview 1 assets. The application embeds them at build time; plugin packages neither include them nor download them at runtime. QuickJS-ng is licensed under MIT (see `quickjs-LICENSE`). The CPython archive includes its upstream `LICENSE` and pure-Python standard library.

| Asset | Upstream release | SHA-256 |
| --- | --- | --- |
| `quickjs-ng-0.18.0.wasm` | [QuickJS-ng v0.18.0, `qjs-wasi.wasm`](https://github.com/quickjs-ng/quickjs/releases/tag/v0.18.0) | `2c218412cb8b17e46ee91bea7556ec38f5b9b6bd6312fddd3ceeed14aa71eaaa` |
| `cpython-3.15.2-wasi-sdk-33.zip` | [CPython WASI build v3.15.2, `python-3.15.2-wasi_sdk-33.zip`](https://github.com/brettcannon/cpython-wasi-build/releases/tag/v3.15.2) | `b8a63559c56760bbdc310dedb74fd69d10bcbafae26b705bea0ad353ad256888` |

When updating, verify the upstream hashes, review the guest module imports and licences, update the bootstrap and SDK's supported versions together, then run `cargo test -p pluginsystem v5::script`. The script standard library and plugin package are mounted read-only with no inherited environment or network access. Each plugin gets private stdin/stdout and its own Wasm instance; only compiled interpreter code and readonly runtime files are shared.
