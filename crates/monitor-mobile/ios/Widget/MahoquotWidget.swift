import SwiftUI
import UIKit
import WidgetKit

private let appGroup = "group.dev.mahoquot.mobile"
private let snapshotFile = "widget-snapshot.json"

struct WidgetAccount: Decodable, Hashable {
    let provider: String
    let label: String
    let window: String
    let remainingPercent: Double
    let resetSeconds: Double?
}

struct WidgetSnapshot: Decodable {
    let version: Int
    let updatedAtMs: Double
    let online: Bool
    let accounts: [WidgetAccount]

    var updatedAt: Date { Date(timeIntervalSince1970: updatedAtMs / 1000) }

    static func load() -> WidgetSnapshot? {
        guard
            let dir = FileManager.default.containerURL(
                forSecurityApplicationGroupIdentifier: appGroup),
            let data = try? Data(contentsOf: dir.appendingPathComponent(snapshotFile))
        else { return nil }
        return try? JSONDecoder().decode(WidgetSnapshot.self, from: data)
    }
}

struct UsageEntry: TimelineEntry {
    let date: Date
    let snapshot: WidgetSnapshot?
}

struct UsageProvider: TimelineProvider {
    func placeholder(in context: Context) -> UsageEntry {
        UsageEntry(date: Date(), snapshot: .preview)
    }

    func getSnapshot(in context: Context, completion: @escaping (UsageEntry) -> Void) {
        completion(UsageEntry(date: Date(), snapshot: WidgetSnapshot.load() ?? .preview))
    }

    func getTimeline(in context: Context, completion: @escaping (Timeline<UsageEntry>) -> Void) {
        let now = Date()
        let entry = UsageEntry(date: now, snapshot: WidgetSnapshot.load())
        let next = Calendar.current.date(byAdding: .minute, value: 15, to: now) ?? now
        completion(Timeline(entries: [entry], policy: .after(next)))
    }
}

extension WidgetSnapshot {
    static let preview = WidgetSnapshot(
        version: 1,
        updatedAtMs: Date().timeIntervalSince1970 * 1000,
        online: true,
        accounts: [
            WidgetAccount(
                provider: "Claude", label: "work", window: "Weekly", remainingPercent: 18,
                resetSeconds: 7200),
            WidgetAccount(
                provider: "Codex", label: "main", window: "5h", remainingPercent: 64,
                resetSeconds: 3600),
            WidgetAccount(
                provider: "Gemini", label: "agy", window: "Daily", remainingPercent: 92,
                resetSeconds: nil),
        ])
}

private enum Palette {
    static let accent = Color(red: 240 / 255, green: 128 / 255, blue: 26 / 255)
    static let ok = Color(red: 63 / 255, green: 185 / 255, blue: 80 / 255)
    static let warn = Color(red: 210 / 255, green: 153 / 255, blue: 34 / 255)
    static let bad = Color(red: 248 / 255, green: 81 / 255, blue: 73 / 255)
    static let canvas = Color(red: 11 / 255, green: 11 / 255, blue: 13 / 255)

    static func tone(remaining: Double) -> Color {
        if remaining <= 0 { return bad }
        if remaining <= 20 { return warn }
        return ok
    }
}

private func resetText(_ seconds: Double?) -> String? {
    guard let seconds, seconds > 0 else { return nil }
    let total = Int(seconds)
    let days = total / 86400
    let hours = (total % 86400) / 3600
    let minutes = (total % 3600) / 60
    if days > 0 { return "\(days)d \(hours)h" }
    if hours > 0 { return "\(hours)h \(minutes)m" }
    return "\(max(minutes, 1))m"
}

private func percentText(_ value: Double) -> String { "\(Int(value.rounded()))%" }

struct UpdatedLabel: View {
    let snapshot: WidgetSnapshot

    var body: some View {
        HStack(spacing: 4) {
            Circle()
                .fill(snapshot.online ? Palette.ok : Palette.bad)
                .frame(width: 6, height: 6)
            Text(snapshot.updatedAt, style: .relative)
                .font(.system(size: 11, weight: .medium))
                .foregroundColor(.secondary)
                .lineLimit(1)
        }
    }
}

struct Ring: View {
    let remaining: Double

    var body: some View {
        ZStack {
            Circle().stroke(Color.primary.opacity(0.12), lineWidth: 7)
            Circle()
                .trim(from: 0, to: CGFloat(max(0, min(remaining, 100)) / 100))
                .stroke(
                    Palette.tone(remaining: remaining),
                    style: StrokeStyle(lineWidth: 7, lineCap: .round)
                )
                .rotationEffect(.degrees(-90))
            Text(percentText(remaining))
                .font(.system(size: 17, weight: .bold, design: .rounded))
                .monospacedDigit()
                .minimumScaleFactor(0.7)
        }
    }
}

struct SmallUsageView: View {
    let snapshot: WidgetSnapshot

    var body: some View {
        if let first = snapshot.accounts.first {
            VStack(alignment: .leading, spacing: 6) {
                HStack {
                    Text("Lowest quota")
                        .font(.system(size: 11, weight: .semibold))
                        .foregroundColor(.secondary)
                    Spacer(minLength: 0)
                }
                HStack(alignment: .center, spacing: 10) {
                    Ring(remaining: first.remainingPercent).frame(width: 58, height: 58)
                    VStack(alignment: .leading, spacing: 2) {
                        Text(first.provider)
                            .font(.system(size: 14, weight: .semibold))
                            .lineLimit(1)
                        Text(first.window)
                            .font(.system(size: 11))
                            .foregroundColor(.secondary)
                            .lineLimit(1)
                        if let reset = resetText(first.resetSeconds) {
                            Text("Resets \(reset)")
                                .font(.system(size: 11))
                                .foregroundColor(.secondary)
                                .lineLimit(1)
                        }
                    }
                }
                Spacer(minLength: 0)
                UpdatedLabel(snapshot: snapshot)
            }
        } else {
            EmptyUsageView(snapshot: snapshot)
        }
    }
}

struct AccountRow: View {
    let account: WidgetAccount

    var body: some View {
        VStack(alignment: .leading, spacing: 3) {
            HStack(spacing: 6) {
                Text(account.provider)
                    .font(.system(size: 12, weight: .semibold))
                    .lineLimit(1)
                Text(account.label)
                    .font(.system(size: 11))
                    .foregroundColor(.secondary)
                    .lineLimit(1)
                Spacer(minLength: 4)
                if let reset = resetText(account.resetSeconds) {
                    Text(reset)
                        .font(.system(size: 11))
                        .foregroundColor(.secondary)
                        .monospacedDigit()
                }
                Text(percentText(account.remainingPercent))
                    .font(.system(size: 12, weight: .bold))
                    .monospacedDigit()
                    .foregroundColor(Palette.tone(remaining: account.remainingPercent))
            }
            GeometryReader { proxy in
                ZStack(alignment: .leading) {
                    Capsule().fill(Color.primary.opacity(0.1))
                    Capsule()
                        .fill(Palette.tone(remaining: account.remainingPercent))
                        .frame(
                            width: proxy.size.width
                                * CGFloat(max(0, min(account.remainingPercent, 100)) / 100))
                }
            }
            .frame(height: 4)
        }
    }
}

struct MediumUsageView: View {
    let snapshot: WidgetSnapshot

    var body: some View {
        if snapshot.accounts.isEmpty {
            EmptyUsageView(snapshot: snapshot)
        } else {
            VStack(alignment: .leading, spacing: 7) {
                HStack {
                    Text("Mahoquot")
                        .font(.system(size: 12, weight: .bold))
                        .foregroundColor(Palette.accent)
                    Spacer()
                    UpdatedLabel(snapshot: snapshot)
                }
                ForEach(snapshot.accounts.prefix(4), id: \.self) { account in
                    AccountRow(account: account)
                }
                Spacer(minLength: 0)
            }
        }
    }
}

struct EmptyUsageView: View {
    let snapshot: WidgetSnapshot?

    var body: some View {
        VStack(alignment: .leading, spacing: 6) {
            Text("Mahoquot")
                .font(.system(size: 12, weight: .bold))
                .foregroundColor(Palette.accent)
            Text(snapshot == nil ? "Open the app to connect your gateway." : "No measured quota yet.")
                .font(.system(size: 12))
                .foregroundColor(.secondary)
            Spacer(minLength: 0)
            if let snapshot { UpdatedLabel(snapshot: snapshot) }
        }
    }
}

struct UsageWidgetView: View {
    @Environment(\.widgetFamily) private var family
    let entry: UsageEntry

    var body: some View {
        Group {
            if let snapshot = entry.snapshot {
                if family == .systemSmall {
                    SmallUsageView(snapshot: snapshot)
                } else {
                    MediumUsageView(snapshot: snapshot)
                }
            } else {
                EmptyUsageView(snapshot: nil)
            }
        }
        .widgetBackground()
    }
}

extension View {
    @ViewBuilder
    func widgetBackground() -> some View {
        if #available(iOS 17.0, *) {
            containerBackground(for: .widget) { Color(UIColor.systemBackground) }
        } else {
            padding().background(Color(UIColor.systemBackground))
        }
    }
}

@main
struct MahoquotWidget: Widget {
    var body: some WidgetConfiguration {
        StaticConfiguration(kind: "MahoquotUsage", provider: UsageProvider()) { entry in
            UsageWidgetView(entry: entry)
        }
        .configurationDisplayName("Quota")
        .description("Remaining quota on your gateway's accounts, lowest first.")
        .supportedFamilies([.systemSmall, .systemMedium])
    }
}
