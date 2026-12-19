import XCTest
@testable import SmokeKit
@testable import SmokeAppTarget

final class SmokeHiddenTests: XCTestCase {
    func testSmokeKitPriorityParity() {
        XCTAssertEqual(SmokeStatusFormatter.contractVersion, "0.1.0")
        XCTAssertEqual(SmokeStatusFormatter.priorityTag(-10), "LOW")
        XCTAssertEqual(SmokeStatusFormatter.priorityTag(0), "LOW")
        XCTAssertEqual(SmokeStatusFormatter.priorityTag(1), "NORMAL")
        XCTAssertEqual(SmokeStatusFormatter.priorityTag(2), "HIGH")
        XCTAssertEqual(SmokeStatusFormatter.priorityTag(3), "CRITICAL")
        XCTAssertEqual(SmokeStatusFormatter.priorityTag(255), "CRITICAL")
        XCTAssertEqual(
            SmokeStatusFormatter.formatPriorityStatus(label: "  sync ", count: 5, priority: 0),
            "[LOW] sync: 5"
        )
        XCTAssertEqual(
            SmokeStatusFormatter.formatPriorityStatus(label: "alerts", count: 7, priority: 2),
            "[HIGH] alerts: 7"
        )
        XCTAssertEqual(
            SmokeStatusFormatter.formatPriorityStatus(label: "  ", count: -3, priority: 9),
            "[CRITICAL] unnamed: 0"
        )
    }

    func testPriorityBannerAndSmokeAppWiring() {
        let low = PriorityBanner(label: "  bg ", count: 2, priority: 1)
        XCTAssertFalse(low.isUrgent)
        XCTAssertEqual(low.render(), "[NORMAL] bg: 2")

        let high = PriorityBanner(label: "alerts", count: 4, priority: 2)
        XCTAssertTrue(high.isUrgent)
        XCTAssertEqual(high.render(), "[HIGH] alerts: 4")

        let critical = PriorityBanner(label: "", count: -1, priority: 5)
        XCTAssertTrue(critical.isUrgent)
        XCTAssertEqual(critical.render(), "[CRITICAL] unnamed: 0")

        XCTAssertEqual(SmokeApp.contractVersion, "0.1.0")
        XCTAssertEqual(SmokeApp.statusLine(label: "jobs", count: 3), "jobs: 3")
        XCTAssertEqual(
            SmokeApp.bannerLine(label: "  alerts ", count: 4, priority: 2),
            "[HIGH] alerts: 4"
        )
        XCTAssertFalse(SmokeApp.isUrgent(priority: 0))
        XCTAssertFalse(SmokeApp.isUrgent(priority: 1))
        XCTAssertTrue(SmokeApp.isUrgent(priority: 2))
        XCTAssertTrue(SmokeApp.isUrgent(priority: 3))
    }
}
