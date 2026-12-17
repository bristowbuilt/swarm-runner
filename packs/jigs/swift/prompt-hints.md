### Swift
- Discovers `Package.swift` at `<dir>` or `<dir>/ios`; runs `swift build` in `--mode fast` and `swift test` in `--mode full`.
- Inside macOS Seatbelt, pass `--disable-sandbox --config-path .build/swiftpm-config --security-path .build/swiftpm-security` to `swift build` / `swift test` (macOS forbids nested `sandbox-exec`, and host `~/Library/org.swift.swiftpm` is read-only inside the sandbox).
- When `project.yml` and `*.xcodeproj` exist (XcodeGen app targets such as `ios/App/`), run `xcodegen generate` whenever adding, moving, or removing `.swift` files so `project.pbxproj` stays in sync (the Swift jig fails fast on unregistered Swift files).
- Avoid force-unwraps (`!`) and unhandled errors on untrusted input; propagate typed `Error` values.
- Requires `swift` on `PATH` (exits `2` if missing).
- Locked PDD specs: never put hardcoded `static func ... { nil }` stubs in a locked Swift test file (the builder cannot edit it). When a red test must compile before the new types exist, declare a protocol seam in the locked test file and resolve the builder's conformance at runtime with `NSClassFromString("<ProviderName>") as? any <Protocol>.Type`; the builder then adds `@objc(<ProviderName>) final class <ProviderName>: NSObject, <Protocol>` in a separate, non-locked test file.
