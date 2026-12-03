// The overview (engine, LayrFS, updates, disk, issues), the menu bar window and the settings.

import FSKit
import SwiftUI

struct Card<Content: View>: View {
    let title: String
    let icon: String
    @ViewBuilder var content: Content

    var body: some View {
        VStack(alignment: .leading, spacing: 8) {
            Label(title, systemImage: icon).font(.headline)
            content
        }
        .padding(14)
        .frame(maxWidth: .infinity, minHeight: 120, alignment: .topLeading)
        .background(.background.secondary, in: RoundedRectangle(cornerRadius: 10))
    }
}

struct StatusDot: View {
    let ok: Bool?
    var body: some View {
        Circle().fill(ok == nil ? Color.gray : (ok! ? Color.green : Color.red)).frame(width: 9, height: 9)
    }
}

struct IssueRow: View {
    @Environment(AppModel.self) private var model
    let issue: Issue

    var body: some View {
        Button {
            model.section = issue.section
        } label: {
            Label(issue.text, systemImage: icon).foregroundStyle(color)
                .frame(maxWidth: .infinity, alignment: .leading)
        }
        .buttonStyle(.plain)
    }

    private var icon: String {
        switch issue.level {
        case .error: "xmark.octagon.fill"
        case .warning: "exclamationmark.triangle.fill"
        case .info: "info.circle.fill"
        }
    }

    private var color: Color {
        switch issue.level {
        case .error: .red
        case .warning: .orange
        case .info: .blue
        }
    }
}

struct OverviewView: View {
    @Environment(AppModel.self) private var model
    @State private var installing = false
    @State private var installMessage: String?

    var body: some View {
        ScrollView {
            VStack(alignment: .leading, spacing: 16) {
                if model.issues.isEmpty {
                    Label("Everything is running.", systemImage: "checkmark.seal.fill")
                        .font(.title3).foregroundStyle(.green)
                } else {
                    VStack(alignment: .leading, spacing: 6) {
                        ForEach(model.issues) { IssueRow(issue: $0) }
                    }
                    .padding(14)
                    .frame(maxWidth: .infinity, alignment: .leading)
                    .background(.background.secondary, in: RoundedRectangle(cornerRadius: 10))
                }
                LazyVGrid(columns: [GridItem(.flexible(), spacing: 16), GridItem(.flexible(), spacing: 16)], spacing: 16) {
                    engine
                    layrfs
                    updates
                    storesCard
                    queue
                    jobs
                }
                if let date = model.lastRefresh {
                    Text("Refreshed \(date.ago)").font(.caption).foregroundStyle(.secondary)
                }
            }
            .padding(20)
        }
        .navigationTitle("Overview")
    }

    private var engine: some View {
        Card(title: "Engine", icon: "engine.combustion") {
            HStack {
                StatusDot(ok: model.daemon.map(\.running))
                Text(model.daemon.map { "Daemon \($0.stateText)" } ?? "No daemon job (ws.layr.daemon)")
            }
            if let v = model.storeVersion {
                Text("layr \(v.binary.text)").font(.callout)
                Text("daemon \(v.daemon?.text ?? "not running"), store format \(v.store.version)")
                    .font(.callout).foregroundStyle(.secondary)
                if !v.compatible { Text("Store: \(v.state)").foregroundStyle(.red) }
            } else if let e = model.storeErrors.values.first {
                Text(e).foregroundStyle(.red).font(.callout)
            }
            HStack {
                if let d = model.daemon {
                    Button("Restart Daemon") {
                        model.perform("Restart the daemon", program: "/bin/launchctl", ["kickstart", "-k", "\(Launchd.domain)/\(d.label)"])
                    }
                }
                Text(Layr.binary).font(.caption).foregroundStyle(.secondary).textSelection(.enabled)
            }
        }
    }

    private var layrfs: some View {
        Card(title: "LayrFS", icon: "externaldrive.connected.to.line.below") {
            HStack {
                StatusDot(ok: model.fsState.map { $0 == .enabled })
                switch model.fsState {
                case .enabled: Text("On. Fast lines (layr line new --fast) mount.")
                case .disabled: Text("Off. Turn it on in File System Extensions.")
                case .missing: Text("\(moduleID) is not installed. Keep Layr in /Applications.")
                case nil: Text("Checking…")
                }
            }
            Button("Open File System Extensions Settings") {
                _ = FSClient.shared.openFileSystemExtensionsSettings()
            }
        }
    }

    private var updates: some View {
        Card(title: "Software Update", icon: "arrow.down.circle") {
            if let release = model.release {
                if model.updateAvailable {
                    Text("layr \(release.version) is available (you have \(model.storeVersion?.binary.version ?? "?")).")
                    HStack {
                        Button(installing ? "Downloading…" : "Download and Install") {
                            installing = true
                            Task {
                                do {
                                    let path = try await Updates.install(release)
                                    installMessage = "Installer opened \(path)."
                                } catch {
                                    installMessage = error.localizedDescription
                                }
                                installing = false
                            }
                        }
                        .disabled(installing || release.pkg == nil)
                        Link("Release Notes", destination: URL(string: release.html_url)!)
                    }
                } else {
                    Text("layr \(release.version) is the newest release.")
                    Link("Release Notes", destination: URL(string: release.html_url)!)
                }
            } else if let e = model.releaseError {
                Text(e).foregroundStyle(.secondary)
            } else {
                Text("Checking GitHub…").foregroundStyle(.secondary)
            }
            if let installMessage { Text(installMessage).font(.caption).foregroundStyle(.secondary) }
            Button("Check Now") { Task { await model.checkUpdates() } }
        }
    }

    private var storesCard: some View {
        Card(title: model.stores.count == 1 ? "Store" : "Stores", icon: "internaldrive") {
            ForEach(model.stores) { store in
                let projects = model.projects.filter { $0.store == store.path }
                VStack(alignment: .leading, spacing: 2) {
                    HStack {
                        if let free = model.freeSpace[store.path] { StatusDot(ok: free >= 20_000_000_000) }
                        Text(store.path).font(.callout).textSelection(.enabled)
                    }
                    Text(storeText(store, projects)).font(.caption).foregroundStyle(.secondary)
                }
            }
            if model.stores.isEmpty { Text("Looking for stores…").foregroundStyle(.secondary) }
            Button("Show Caches") { model.section = .caches }
        }
    }

    private func storeText(_ store: FoundStore, _ projects: [ProjectRef]) -> String {
        var parts = ["\(projects.count) projects, \(projects.map(\.lines).reduce(0, +)) lines"]
        if store.daemon { parts.append("daemon") }
        if let free = model.freeSpace[store.path] { parts.append("\(free.bytes) free") }
        return parts.joined(separator: ", ")
    }

    private var queue: some View {
        Card(title: "Merge Queue", icon: "tray.full") {
            Text("\(model.queue.filter { $0.item.status == "pending" }.count) pending in \(model.projects.count) projects, "
                + "\(model.myPending.count) of them yours")
            if model.myFailedToday.isEmpty {
                Text("None of your entries failed today.").foregroundStyle(.secondary)
            } else {
                Text("\(model.myFailedToday.count) of your entries failed today.").foregroundStyle(.orange)
            }
            ForEach(model.queueErrors, id: \.self) { Text($0).foregroundStyle(.red).font(.caption) }
            Button("Show Queue") { model.section = .queue }
        }
    }

    private var jobs: some View {
        Card(title: "Jobs", icon: "clock.arrow.2.circlepath") {
            let active = model.jobs.filter { $0.movedTo == nil }
            Text("\(active.filter(\.loaded).count) of \(active.count) loaded, \(active.filter(\.running).count) running")
            let failing = model.jobs.filter(\.failing)
            if failing.isEmpty {
                Text("No job failed on its last run.").foregroundStyle(.secondary)
            } else {
                ForEach(failing) { Text("\($0.label): \($0.stateText)").foregroundStyle(.orange) }
            }
            Button("Show Jobs") { model.section = .jobs }
        }
    }
}

struct MenuBarView: View {
    @Environment(AppModel.self) private var model
    @Environment(\.openWindow) private var openWindow

    var body: some View {
        VStack(alignment: .leading, spacing: 8) {
            HStack {
                Text("Layr").font(.headline)
                Spacer()
                Text(model.storeVersion?.binary.version ?? "").foregroundStyle(.secondary)
            }
            Divider()
            if model.issues.isEmpty {
                Label("Everything is running.", systemImage: "checkmark.seal.fill").foregroundStyle(.green)
            } else {
                ForEach(model.issues) { issue in
                    IssueRow(issue: issue)
                        .simultaneousGesture(TapGesture().onEnded { show() })
                }
            }
            Divider()
            HStack { StatusDot(ok: model.daemon.map(\.running)); Text("Daemon") }
            HStack { StatusDot(ok: model.fsState.map { $0 == .enabled }); Text("LayrFS") }
            Text("Queue: \(model.myPending.count) of yours pending")
            if let free = model.freeSpace.values.min() { Text("\(free.bytes) free") }
            if !model.myPending.isEmpty {
                Divider()
                ForEach(model.myPending.prefix(5)) { e in
                    Text("• \(e.item.label) (\(model.label(e.project)))").lineLimit(1).font(.callout)
                }
            }
            Divider()
            HStack {
                Button("Open Layr") { show() }
                Button("Refresh") { Task { await model.refresh() } }
                Spacer()
                Button("Quit") { NSApp.terminate(nil) }
            }
        }
        .padding(12)
        .frame(width: 340)
    }

    private func show() {
        openWindow(id: "main")
        NSApp.activate()
    }
}

struct SettingsView: View {
    @AppStorage(Prefs.layrPath) private var layrPath = ""
    @AppStorage(Prefs.layrRoot) private var layrRoot = ""
    @AppStorage(Prefs.tokenFile) private var tokenFile = ""
    @AppStorage(Prefs.remote) private var remote = "cloud"
    @AppStorage(Prefs.interval) private var interval = 30.0
    @AppStorage(Prefs.notify) private var notify = true
    @State private var login = AppModel.launchAtLogin

    var body: some View {
        Form {
            Section("layr") {
                TextField("layr binary", text: $layrPath, prompt: Text(Layr.binary))
                TextField("Extra store (LAYR_ROOT)", text: $layrRoot, prompt: Text("none"))
                Text("The app shows the projects of all stores that `layr store list` finds. Add a store here that it does not find.")
                    .font(.caption).foregroundStyle(.secondary)
                TextField("Gateway token file", text: $tokenFile, prompt: Text("none"))
                TextField("Remote for queue pushes", text: $remote)
            }
            Section("App") {
                Stepper("Refresh every \(Int(interval)) s", value: $interval, in: 10...600, step: 10)
                Toggle("Notifications (merged and failed entries, updates)", isOn: $notify)
                    .onChange(of: notify) { _, on in if on { Task { _ = await AppModel.enableNotifications() } } }
                Toggle("Open at login", isOn: $login)
                    .onChange(of: login) { _, on in AppModel.launchAtLogin = on }
            }
        }
        .formStyle(.grouped)
        .frame(width: 520)
        .padding()
    }
}
