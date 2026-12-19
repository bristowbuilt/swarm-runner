import Foundation
import SmokeKit

public enum SmokeApp {
    public static var contractVersion: String {
        SmokeStatusFormatter.contractVersion
    }

    public static func statusLine(label: String, count: Int) -> String {
        SmokeStatusFormatter.formatStatus(label: label, count: count)
    }
}
