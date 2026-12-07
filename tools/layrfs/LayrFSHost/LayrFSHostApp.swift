// Layr.app: the LayrFS extension, a menu bar status and a window that shows the layr store of this Mac (lines,
// caches, the merge queue, machines, launchd jobs) with the actions of the CLI.
//
// For layr (no window):
//   Layr --status         prints "enabled", "disabled" or "missing" and exits
//   Layr --open-settings  opens the File System Extensions settings and exits

import FSKit
import SwiftUI

@main
enum Entry {
    static func main() {
        let args = CommandLine.arguments.dropFirst()
        if args.contains("--status") {
            Task {
                do {
                    print(try await moduleState().rawValue)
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
        LayrApp.main()
    }
}

struct LayrApp: App {
    @State private var model = AppModel()

    var body: some Scene {
        Window("Layr", id: "main") {
            MainView()
                .environment(model)
                .onAppear { model.start() }
        }
        .defaultSize(width: 1100, height: 700)
        .commands {
            CommandGroup(after: .appInfo) {
                Button("Check for Updates…") {
                    model.section = .overview
                    Task { await model.checkUpdates() }
                }
            }
            CommandGroup(replacing: .newItem) {}
            CommandMenu("Store") {
                Button("Refresh") { Task { await model.refresh() } }.keyboardShortcut("r")
            }
        }

        MenuBarExtra {
            MenuBarView()
                .environment(model)
                .onAppear { model.start() }
        } label: {
            Image(systemName: menuIcon)
        }
        .menuBarExtraStyle(.window)

        Settings {
            SettingsView()
                .environment(model)
        }
    }

    private var menuIcon: String {
        switch model.health {
        case .error: "exclamationmark.triangle.fill"
        case .warning: "exclamationmark.triangle"
        default: "square.stack.3d.up"
        }
    }
}

struct MainView: View {
    @Environment(AppModel.self) private var model

    var body: some View {
        @Bindable var model = model
        NavigationSplitView {
            List(Pane.allCases, selection: Binding(get: { model.section }, set: { model.section = $0 ?? .overview })) { s in
                Label(s.rawValue, systemImage: s.icon)
                    .badge(badge(s))
                    .tag(s)
            }
            .navigationSplitViewColumnWidth(min: 170, ideal: 190)
        } detail: {
            Group {
                switch model.section {
                case .overview: OverviewView()
                case .lines: LinesView()
                case .caches: CachesView()
                case .queue: QueueView()
                case .machines: MachinesView()
                case .jobs: JobsView()
                case .troubleshoot: TroubleshootView()
                }
            }
            .toolbar {
                ToolbarItem(placement: .primaryAction) {
                    Button {
                        Task { await model.refresh() }
                    } label: {
                        if model.refreshing { ProgressView().controlSize(.small) } else { Image(systemName: "arrow.clockwise") }
                    }
                    .help("Refresh")
                }
            }
        }
        .sheet(item: $model.console) { _ in ConsoleView() }
    }

    private func badge(_ s: Pane) -> Int {
        switch s {
        case .queue: model.queuedChanges.count
        case .jobs: model.jobs.filter(\.failing).count
        default: 0
        }
    }
}

/// A menu that runs an action for one project or for all of them.
struct ProjectMenu: View {
    @Environment(AppModel.self) private var model
    let title: String
    let action: ([ProjectRef]) -> Void

    init(_ title: String, action: @escaping ([ProjectRef]) -> Void) {
        self.title = title
        self.action = action
    }

    var body: some View {
        Menu(title) {
            Button("All Projects") { action(model.projects) }
            Divider()
            ForEach(model.projects) { p in Button(model.label(p)) { action([p]) } }
        }
        .fixedSize()
        .disabled(model.projects.isEmpty)
    }
}

/// The errors of a list, one per project.
struct ErrorBanners: View {
    let errors: [String]
    var body: some View {
        ForEach(errors, id: \.self) { ErrorBanner(text: $0) }
    }
}

/// The output of a command the app ran for a person.
struct ConsoleView: View {
    @Environment(AppModel.self) private var model
    @Environment(\.dismiss) private var dismiss

    var body: some View {
        VStack(alignment: .leading, spacing: 10) {
            if let run = model.console {
                HStack {
                    Text(run.title).font(.headline)
                    Spacer()
                    if run.running {
                        ProgressView().controlSize(.small)
                    } else if let status = run.status {
                        Label(status == 0 ? "Done" : "Exit \(status)",
                              systemImage: status == 0 ? "checkmark.circle.fill" : "xmark.octagon.fill")
                            .foregroundStyle(status == 0 ? .green : .red)
                    }
                }
                Text(run.command).font(.system(.caption, design: .monospaced)).foregroundStyle(.secondary)
                    .textSelection(.enabled)
                ScrollView {
                    Text(run.running ? "Running…" : run.output)
                        .font(.system(.body, design: .monospaced))
                        .frame(maxWidth: .infinity, alignment: .leading)
                        .textSelection(.enabled)
                        .padding(8)
                }
                .background(.background.secondary, in: RoundedRectangle(cornerRadius: 6))
                HStack {
                    Button("Copy Output") {
                        NSPasteboard.general.clearContents()
                        NSPasteboard.general.setString(run.command + "\n" + run.output, forType: .string)
                    }
                    Spacer()
                    Button("Close") { dismiss() }.keyboardShortcut(.defaultAction)
                }
            }
        }
        .padding(16)
        .frame(minWidth: 640, minHeight: 380)
    }
}
