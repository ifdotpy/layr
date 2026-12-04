// Layr2.app: minimal macOS 27 host application embedding the LayrFS2 FSKit extension
// (`dev.layr.fshost2.fs`, FSShortName `layrfs2`).
//
// CLI modes (no window):
//   Layr2 --status         prints "enabled", "disabled", or "missing" and exits
//   Layr2 --open-settings  opens File System Extensions settings and exits

import Darwin
import Foundation
import FSKit
import SwiftUI

private let layrFS2ModuleID = "dev.layr.fshost2.fs"

enum LayrFS2ModuleState: String {
    case enabled
    case disabled
    case missing
}

func queryLayrFS2ModuleState() async throws -> LayrFS2ModuleState {
    let matching = try await FSClient.shared.installedExtensions.filter {
        $0.bundleIdentifier == layrFS2ModuleID
    }
    if matching.isEmpty {
        return .missing
    }
    return matching.contains { $0.isEnabled } ? .enabled : .disabled
}

@main
enum LayrFS2HostEntry {
    static func main() {
        let args = CommandLine.arguments.dropFirst()
        if args.contains("--status") {
            Task {
                do {
                    print(try await queryLayrFS2ModuleState().rawValue)
                    exit(0)
                } catch {
                    FileHandle.standardError.write(Data("FSClient: \(error.localizedDescription)\n".utf8))
                    exit(1)
                }
            }
            dispatchMain()
        }
        if args.contains("--open-settings") {
            Task { @MainActor in
                _ = FSClient.shared.openFileSystemExtensionsSettings()
                exit(0)
            }
            dispatchMain()
        }
        LayrFS2HostApp.main()
    }
}

struct LayrFS2HostApp: App {
    var body: some Scene {
        Window("Layr2", id: "main") {
            LayrFS2StatusView()
        }
        .defaultSize(width: 440, height: 220)
    }
}

struct LayrFS2StatusView: View {
    @State private var state: LayrFS2ModuleState?
    @State private var errorText: String?
    @State private var refreshing = false

    var body: some View {
        VStack(alignment: .leading, spacing: 14) {
            HStack {
                Image(systemName: statusIcon)
                    .font(.title2)
                    .foregroundStyle(statusColor)
                VStack(alignment: .leading, spacing: 2) {
                    Text("LayrFS2 File System Extension")
                        .font(.headline)
                    Text(layrFS2ModuleID)
                        .font(.system(.caption, design: .monospaced))
                        .foregroundStyle(.secondary)
                }
                Spacer()
                if refreshing {
                    ProgressView().controlSize(.small)
                }
            }

            Divider()

            HStack {
                Text("Status:")
                    .foregroundStyle(.secondary)
                Text(statusLabel)
                    .fontWeight(.medium)
                Spacer()
            }

            if let errorText {
                Text(errorText)
                    .font(.caption)
                    .foregroundStyle(.red)
                    .textSelection(.enabled)
            }

            Spacer()

            HStack {
                Button("Open File System Extensions Settings") {
                    _ = FSClient.shared.openFileSystemExtensionsSettings()
                }
                Spacer()
                Button("Refresh") {
                    Task { await refresh() }
                }
            }
        }
        .padding(20)
        .frame(minWidth: 420, minHeight: 200)
        .task {
            await refresh()
        }
    }

    private var statusLabel: String {
        switch state {
        case .enabled: "Enabled (layrfs2)"
        case .disabled: "Disabled"
        case .missing: "Not Registered"
        case nil: "Checking…"
        }
    }

    private var statusIcon: String {
        switch state {
        case .enabled: "checkmark.circle.fill"
        case .disabled: "exclamationmark.triangle.fill"
        case .missing: "xmark.circle.fill"
        case nil: "hourglass"
        }
    }

    private var statusColor: Color {
        switch state {
        case .enabled: .green
        case .disabled: .orange
        case .missing: .secondary
        case nil: .secondary
        }
    }

    @MainActor
    private func refresh() async {
        refreshing = true
        defer { refreshing = false }
        do {
            state = try await queryLayrFS2ModuleState()
            errorText = nil
        } catch {
            errorText = error.localizedDescription
        }
    }
}
