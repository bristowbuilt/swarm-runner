import Foundation

public enum SmokeStatusFormatter {
    public static let contractVersion = "0.1.0"

    public static func priorityTag(_ priority: Int) -> String {
        if priority <= 0 {
            return "LOW"
        }
        switch priority {
        case 1:
            return "NORMAL"
        case 2:
            return "HIGH"
        default:
            return "CRITICAL"
        }
    }

    public static func formatStatus(label: String, count: Int) -> String {
        let clean = label.trimmingCharacters(in: .whitespacesAndNewlines)
        let name = clean.isEmpty ? "unnamed" : clean
        return "\(name): \(max(0, count))"
    }

    public static func formatPriorityStatus(label: String, count: Int, priority: Int) -> String {
        "[\(priorityTag(priority))] \(formatStatus(label: label, count: count))"
    }
}
