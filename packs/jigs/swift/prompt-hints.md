### Swift
- Discovers `Package.swift` at `<dir>` or `<dir>/ios`; runs `swift build` in `--mode fast` and `swift test` in `--mode full`.
- Inside macOS Seatbelt, pass `--disable-sandbox` to `swift build` / `swift test` (macOS forbids the nested `sandbox-exec` SwiftPM uses for `Package.swift`).
- Avoid force-unwraps (`!`) and unhandled errors on untrusted input; propagate typed `Error` values.
- Requires `swift` on `PATH` (exits `2` if missing).
