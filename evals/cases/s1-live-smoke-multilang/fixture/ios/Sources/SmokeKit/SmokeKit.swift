import Foundation

public enum SmokeStatusFormatter {
    public static let contractVersion = "0.1.0"

    public static func formatStatus(label: String, count: Int) -> String {
        let clean = label.trimmingCharacters(in: .whitespacesAndNewlines)
        let name = clean.isEmpty ? "unnamed" : clean
        return "\(name): \(max(0, count))"
    }
}
