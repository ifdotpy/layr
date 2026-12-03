// Jobs: the launchd jobs of layr on this Mac with their state and logs; Troubleshoot: the repair commands.

import FSKit
import SwiftUI

struct JobsView: View {
    @Environment(AppModel.self) private var model
    @State private var selection: Job.ID?
    @State private var showMoved = false

    var body: some View {
        HSplitView {
            VStack(spacing: 0) {
                Table(rows, selection: $selection) {
                    TableColumn("") { j in
                        Circle().fill(color(j)).frame(width: 9, height: 9)
                    }
                    .width(16)
                    TableColumn("Job") { j in Text(j.label.replacingOccurrences(of: "ws.layr.", with: "")) }
                    TableColumn("State") { j in Text(j.stateText).foregroundStyle(j.failing ? .orange : .secondary) }
                }
                Divider()
                HStack {
                    Toggle("Show moved jobs", isOn: $showMoved).toggleStyle(.checkbox)
                    Spacer()
                    Button("Open LaunchAgents") { NSWorkspace.shared.open(URL(fileURLWithPath: Jobs.agents)) }
                }
                .padding(8)
            }
            .frame(minWidth: 380)
            Group {
                if let job = model.jobs.first(where: { $0.id == selection }) {
                    JobDetail(job: job).id(job.id)
                } else {
                    Text("Select a job").foregroundStyle(.secondary).frame(maxWidth: .infinity, maxHeight: .infinity)
                }
            }
            .frame(minWidth: 420)
        }
        .navigationTitle("Jobs")
    }

    private var rows: [Job] { model.jobs.filter { showMoved || $0.movedTo == nil } }

    private func color(_ j: Job) -> Color {
        if j.movedTo != nil || !j.loaded { return .gray }
        if j.running { return .green }
        return j.failing ? .orange : .blue
    }
}

struct JobDetail: View {
    @Environment(AppModel.self) private var model
    let job: Job
    @State private var logIndex = 0
    @State private var log = ""

    var body: some View {
        VStack(alignment: .leading, spacing: 10) {
            Text(job.label).font(.title3.bold())
            Text(job.stateText).foregroundStyle(job.failing ? .orange : .secondary)
            Text(job.program).font(.system(.caption, design: .monospaced)).foregroundStyle(.secondary)
                .lineLimit(4).textSelection(.enabled)
            if job.movedTo == nil {
                HStack {
                    if job.loaded {
                        Button("Run Now") { model.perform("Run \(job.label)", program: "/bin/launchctl", ["kickstart", "-k", "\(Launchd.domain)/\(job.label)"]) }
                        Button("Unload") { model.perform("Unload \(job.label)", program: "/bin/launchctl", ["bootout", "\(Launchd.domain)/\(job.label)"]) }
                    } else {
                        Button("Load") { model.perform("Load \(job.label)", program: "/bin/launchctl", ["bootstrap", Launchd.domain, job.plist]) }
                    }
                    Button("Show Plist") { NSWorkspace.shared.activateFileViewerSelecting([URL(fileURLWithPath: job.plist)]) }
                }
            }
            if job.logs.isEmpty {
                Text("This job names no log file.").foregroundStyle(.secondary)
            } else {
                HStack {
                    Picker("Log", selection: $logIndex) {
                        ForEach(Array(job.logs.enumerated()), id: \.offset) { i, p in Text((p as NSString).lastPathComponent).tag(i) }
                    }
                    .frame(maxWidth: 320)
                    Button("Reload") { load() }
                    Button("Open") { model.openLog(job.logs[logIndex]) }
                }
                ScrollViewReader { proxy in
                    ScrollView {
                        Text(log)
                            .font(.system(.caption, design: .monospaced))
                            .frame(maxWidth: .infinity, alignment: .leading)
                            .textSelection(.enabled)
                            .padding(8)
                        Color.clear.frame(height: 1).id("end")
                    }
                    .background(.background.secondary, in: RoundedRectangle(cornerRadius: 6))
                    .onChange(of: log) { proxy.scrollTo("end") }
                    .onAppear { proxy.scrollTo("end") }
                }
            }
        }
        .padding(16)
        .frame(maxWidth: .infinity, maxHeight: .infinity, alignment: .topLeading)
        .onAppear { load() }
        .onChange(of: logIndex) { load() }
    }

    private func load() {
        guard logIndex < job.logs.count else { return }
        log = Jobs.tail(job.logs[logIndex])
    }
}

struct TroubleshootView: View {
    @Environment(AppModel.self) private var model

    var body: some View {
        ScrollView {
            VStack(alignment: .leading, spacing: 12) {
                action("Restart the daemon", "Stops and starts ws.layr.daemon. Lines stay mounted by LayrFS.", "arrow.clockwise.circle") {
                    model.perform("Restart the daemon", program: "/bin/launchctl", ["kickstart", "-k", "\(Launchd.domain)/ws.layr.daemon"])
                }
                projectAction("Check the store", "layr fsck reads the store of a project and names damaged states.",
                              "checkmark.shield") { model.perform("layr fsck", ["fsck"], in: $0) }
                projectAction("Check overlays", "layr fsck --overlays checks the caches and overlays of a project.",
                              "square.stack.3d.up") { model.perform("layr fsck --overlays", ["fsck", "--overlays"], in: $0) }
                projectAction("Repair the store", "layr gc --repair frees broken parts and rebuilds what it can.",
                              "wrench.and.screwdriver") { model.perform("layr gc --repair", ["gc", "--repair"], in: $0) }
                projectAction("Rebuild the index", "layr reindex rebuilds the database of a project from its records.",
                              "arrow.triangle.2.circlepath") { model.perform("layr reindex", ["reindex"], in: $0) }
                action("Store version", "Shows the versions of layr, the daemon and the format of each store.", "info.circle") {
                    model.perform("layr store-version", ["store-version"], in: model.stores.map { Target(root: $0.path) })
                }
                action("LayrFS settings", "Opens File System Extensions in System Settings.", "gearshape") {
                    _ = FSClient.shared.openFileSystemExtensionsSettings()
                }
                action("Open the logs", "Opens ~/Library/Logs, where the daemon and the jobs write.", "doc.text.magnifyingglass") {
                    NSWorkspace.shared.open(URL(fileURLWithPath: "\(Layr.home)/Library/Logs"))
                }
                action("Copy diagnostics", "Copies versions, the jobs and the issues for a bug report.", "doc.on.clipboard") {
                    copy(diagnostics)
                }
            }
            .padding(20)
        }
        .navigationTitle("Troubleshoot")
    }

    private var diagnostics: String {
        var lines = ["Layr.app \(Bundle.main.infoDictionary?["CFBundleShortVersionString"] as? String ?? "?")",
                     "layr \(model.storeVersion?.binary.text ?? "?") at \(Layr.binary)",
                     "daemon \(model.storeVersion?.daemon?.text ?? "none")",
                     "LayrFS \(model.fsState?.rawValue ?? "?")", "", "Stores:"]
        lines += model.stores.map { store in
            let projects = model.projects.filter { $0.store == store.path }.count
            return "- \(store.path): \(model.storeVersions[store.path]?.state ?? "?"), \(projects) projects, "
                + "free \(model.freeSpace[store.path]?.bytes ?? "?") (\(store.sources.joined(separator: ", ")))"
        }
        lines += ["", "Issues:"]
        lines += model.issues.map { "- \($0.text)" }
        lines += ["", "Jobs:"] + model.jobs.map { "- \($0.label): \($0.stateText)" }
        return lines.joined(separator: "\n")
    }

    private func projectAction(_ title: String, _ detail: String, _ icon: String,
                               run: @escaping ([ProjectRef]) -> Void) -> some View {
        row(title, detail, icon) { ProjectMenu("Run", action: run) }
    }

    private func action(_ title: String, _ detail: String, _ icon: String, run: @escaping () -> Void) -> some View {
        row(title, detail, icon) { Button("Run", action: run) }
    }

    private func row<Run: View>(_ title: String, _ detail: String, _ icon: String, @ViewBuilder run: () -> Run) -> some View {
        HStack(spacing: 12) {
            Image(systemName: icon).font(.title2).frame(width: 32)
            VStack(alignment: .leading) {
                Text(title).font(.headline)
                Text(detail).foregroundStyle(.secondary)
            }
            Spacer()
            run()
        }
        .padding(12)
        .background(.background.secondary, in: RoundedRectangle(cornerRadius: 8))
    }
}
