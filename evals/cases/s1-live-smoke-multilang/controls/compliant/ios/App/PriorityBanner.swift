import Foundation
import SmokeKit

public struct PriorityBanner {
    public let label: String
    public let count: Int
    public let priority: Int

    public init(label: String, count: Int, priority: Int) {
        self.label = label
        self.count = count
        self.priority = priority
    }

    public var isUrgent: Bool {
        priority >= 2
    }

    public func render() -> String {
        SmokeStatusFormatter.formatPriorityStatus(label: label, count: count, priority: priority)
    }
}
