import XCTest
@testable import SmokeKit

final class SmokeKitTests: XCTestCase {
    func testFormatsTrimmedAndEmptyLabels() {
        XCTAssertEqual(SmokeStatusFormatter.contractVersion, "0.1.0")
        XCTAssertEqual(SmokeStatusFormatter.formatStatus(label: "  jobs ", count: 3), "jobs: 3")
        XCTAssertEqual(SmokeStatusFormatter.formatStatus(label: "   ", count: -2), "unnamed: 0")
    }
}
