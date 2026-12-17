import XCTest
@testable import SmokeKit

final class SmokeKitTests: XCTestCase {
    func testFormatsTrimmedAndEmptyLabels() {
        XCTAssertEqual(SmokeStatusFormatter.contractVersion, "0.1.0")
        XCTAssertEqual(SmokeStatusFormatter.formatStatus(label: "  jobs ", count: 3), "jobs: 3")
        XCTAssertEqual(SmokeStatusFormatter.formatStatus(label: "   ", count: -2), "unnamed: 0")
    }

    func testPriorityTagsAndPriorityStatusParity() {
        XCTAssertEqual(SmokeStatusFormatter.priorityTag(-4), "LOW")
        XCTAssertEqual(SmokeStatusFormatter.priorityTag(0), "LOW")
        XCTAssertEqual(SmokeStatusFormatter.priorityTag(1), "NORMAL")
        XCTAssertEqual(SmokeStatusFormatter.priorityTag(2), "HIGH")
        XCTAssertEqual(SmokeStatusFormatter.priorityTag(3), "CRITICAL")
        XCTAssertEqual(SmokeStatusFormatter.priorityTag(99), "CRITICAL")
        XCTAssertEqual(
            SmokeStatusFormatter.formatPriorityStatus(label: "  jobs ", count: 3, priority: 2),
            "[HIGH] jobs: 3"
        )
        XCTAssertEqual(
            SmokeStatusFormatter.formatPriorityStatus(label: " \n ", count: -5, priority: -1),
            "[LOW] unnamed: 0"
        )
    }
}
