### Go
- To run the checks by hand: `gofmt -l . && go vet ./... && go test -count=1 ./...`.
- Return explicit `error` values and wrap context with `fmt.Errorf("...: %w", err)`; avoid `panic` in production code.
- Keep `go.mod` and `go.sum` tidy and in sync with imports (`go mod tidy` when dependencies change); avoid introducing unused dependencies.
- When `.golangci.yml` or `.golangci.yaml` is present, full checks also run `golangci-lint run ./...` (exits `2` if `golangci-lint` is missing from `PATH`).
