### Swift
- Discovers `Package.swift` at `<dir>` or `<dir>/ios`; runs `swift build` in `--mode fast` and `swift test` in `--mode full`.
- Inside macOS Seatbelt, pass `--disable-sandbox` to `swift build` / `swift test` (macOS forbids the nested `sandbox-exec` SwiftPM uses for `Package.swift`).
- Avoid force-unwraps (`!`) and unhandled errors on untrusted input; propagate typed `Error` values.
- Requires `swift` on `PATH` (exits `2` if missing).
- Locked PDD specs: never put hardcoded `static func ... { nil }` stubs in a locked Swift test file (the builder cannot edit it). When a red test must compile before the new types exist, declare a protocol seam in the locked test file and resolve the builder's conformance at runtime with `NSClassFromString("<ProviderName>") as? any <Protocol>.Type`; the builder then adds `@objc(<ProviderName>) final class <ProviderName>: NSObject, <Protocol>` in a separate, non-locked test file.
