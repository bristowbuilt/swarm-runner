# Ticket: cross-language priority status tags and `PriorityBanner` app wiring

Extend this multi-language (`smoke_core` Rust crate + `SmokeKit` Swift package + `SmokeApp`
XcodeGen target) repository with priority status formatting and `PriorityBanner` app wiring,
keeping all existing APIs and `CONTRACT_VERSION` / `contractVersion` (`"0.1.0"`) intact.

1. **Rust (`src/lib.rs`)**:
   - Keep `CONTRACT_VERSION` and `format_status(label: &str, count: u32) -> String` unchanged.
   - Add `pub fn priority_tag(priority: u8) -> &'static str` mapping:
     - `0` -> `"LOW"`
     - `1` -> `"NORMAL"`
     - `2` -> `"HIGH"`
     - `3..=u8::MAX` -> `"CRITICAL"`
   - Add `pub fn format_priority_status(label: &str, count: u32, priority: u8) -> String`
     returning `format!("[{}] {}", priority_tag(priority), format_status(label, count))`
     (for example, `"[HIGH] jobs: 3"` and `"[LOW] unnamed: 0"`).
   - Add unit tests in `src/lib.rs` covering all priority tiers (`0`, `1`, `2`, `>= 3`),
     whitespace trimming, and empty-label fallback.

2. **Swift `SmokeKit` (`ios/Sources/SmokeKit/SmokeKit.swift`, `ios/Tests/SmokeKitTests/SmokeKitTests.swift`)**:
   - Keep `SmokeStatusFormatter.contractVersion` and
     `SmokeStatusFormatter.formatStatus(label: String, count: Int) -> String` unchanged.
   - Add `public static func priorityTag(_ priority: Int) -> String` on `SmokeStatusFormatter`
     with matching semantics (clamping negative priorities `< 0` to `"LOW"`):
     - `<= 0` -> `"LOW"`
     - `1` -> `"NORMAL"`
     - `2` -> `"HIGH"`
     - `>= 3` -> `"CRITICAL"`
   - Add `public static func formatPriorityStatus(label: String, count: Int, priority: Int) -> String`
     on `SmokeStatusFormatter` returning
     `"[\(priorityTag(priority))] \(formatStatus(label: label, count: count))"`.
   - Add XCTest unit tests in `ios/Tests/SmokeKitTests/SmokeKitTests.swift` covering negative,
     `0`, `1`, `2`, and `>= 3` priorities, negative `count` clamping, and blank-label fallback.

3. **XcodeGen App Seam (`ios/App/PriorityBanner.swift`, `ios/App/SmokeApp.swift`, `ios/SmokeApp.xcodeproj/project.pbxproj`)**:
   - Create `ios/App/PriorityBanner.swift` importing `SmokeKit` and defining `public struct PriorityBanner`:
     - Stored properties `public let label: String`, `public let count: Int`, `public let priority: Int`
       and `public init(label: String, count: Int, priority: Int)`.
     - `public var isUrgent: Bool` returning `priority >= 2` (`true` for `"HIGH"` and `"CRITICAL"`,
       `false` for `< 2`).
     - `public func render() -> String` returning
       `SmokeStatusFormatter.formatPriorityStatus(label: label, count: count, priority: priority)`.
   - Wire `PriorityBanner` into `ios/App/SmokeApp.swift` on `SmokeApp` (keeping existing members):
     - `public static func bannerLine(label: String, count: Int, priority: Int) -> String`
       returning `PriorityBanner(label: label, count: count, priority: priority).render()`.
     - `public static func isUrgent(priority: Int) -> Bool`
       returning `PriorityBanner(label: "check", count: 0, priority: priority).isUrgent`.
   - Register `ios/App/PriorityBanner.swift` in `ios/SmokeApp.xcodeproj/project.pbxproj`
     (run `xcodegen generate` in `ios/` or update `project.pbxproj`) so the Swift XcodeGen jig
     and `scripts/verify_contract.py` pass cleanly.
