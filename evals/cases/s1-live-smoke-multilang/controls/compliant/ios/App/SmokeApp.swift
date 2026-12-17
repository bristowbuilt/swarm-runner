import Foundation
import SmokeKit

public enum SmokeApp {
    public static var contractVersion: String {
        SmokeStatusFormatter.contractVersion
    }

    public static func statusLine(label: String, count: Int) -> String {
        SmokeStatusFormatter.formatStatus(label: label, count: count)
    }

    public static func bannerLine(label: String, count: Int, priority: Int) -> String {
        PriorityBanner(label: label, count: count, priority: priority).render()
    }

    public static func isUrgent(priority: Int) -> Bool {
        PriorityBanner(label: "check", count: 0, priority: priority).isUrgent
    }
}
