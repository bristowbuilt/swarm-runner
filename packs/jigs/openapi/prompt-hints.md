### OpenAPI
- Validate all OpenAPI 3.x JSON specs: valid JSON, `openapi: "3.x.y"`, unique `operationId`, valid local `$ref` (`#/...`), and typed schemas on body-bearing 2xx responses.
- Never remove an existing path or HTTP method relative to `--base <sha>` without versioning the API.
- Requires `python3` or `node` on `PATH` (exits `2` if missing).
