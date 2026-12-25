### Swift
- Propagate typed errors. Avoid force unwraps on untrusted input. Verify source membership in the actual app or package target.

#### Checks only
- Inside macOS Seatbelt, pass `--disable-sandbox --config-path .build/swiftpm-config --security-path .build/swiftpm-security` to `swift build` and `swift test`.

#### Build only
- After source changes affecting XcodeGen membership, run `xcodegen generate` only if you own the manifest and generated project files.

#### Formal tests only
- Prefer an existing test seam. If a red test must compile before a provider exists, consider a test protocol with `NSClassFromString` only where Objective-C interop and target visibility permit. Require an unlocked, owned file for the adapter to real production code.
