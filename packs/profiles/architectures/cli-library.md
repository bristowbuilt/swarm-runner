### Architecture: `cli-library`
- Layers depend inward only: `cli` -> `adapters` -> `core`, and `cli` -> `core`.
- `src/core/**` has no filesystem, subprocess, network, async runtime or database imports, so its pure logic is easy to unit-, property- and mutation-test.
- Handle untrusted input at the adapter boundary: parse it into validated newtypes there, and keep orchestration and domain rules inside exhaustive and pure.
