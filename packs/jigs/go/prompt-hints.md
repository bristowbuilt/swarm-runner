### Go
- Return explicit errors. Wrap causes with `%w` and context. Avoid production panics.
- Keep `go.mod` and `go.sum` consistent with imports.

#### Checks only
- Check formatting, `go vet ./...` and `go test -count=1 ./...`. Run `golangci-lint` when configured.

#### Build only
- Run `go mod tidy` only for required dependency changes when you own both module files. Review the resulting diff.
