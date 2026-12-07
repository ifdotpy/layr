// Workspaces: instant CoW workspaces (`layr fork --list --json`) across every project and Layr home.

import SwiftUI

struct LinesView: View {
    @Environment(AppModel.self) private var model
    @State private var selection: WorkspaceRow.ID?
    @State private var search = ""
    @State private var dirtyOnly = false
    @State private var creating = false
    @State private var closing: Scoped<WorkspaceLine>?
    @State private var sort = [KeyPathComparator(\WorkspaceRow.name)]

    var body: some View {
        HSplitView {
            VStack(spacing: 0) {
                ErrorBanners(errors: model.linesErrors)
                Table(rows, selection: $selection, sortOrder: $sort) {
                    TableColumn("Workspace", value: \.name) { r in
                        Text(r.name).fontWeight(r.name == "main" ? .semibold : .regular)
                    }
                    TableColumn("Project", value: \.projectName) { r in
                        Text(model.label(r.line.project)).foregroundStyle(.secondary)
                    }
                    .width(min: 80, ideal: 130)
                    TableColumn("Mount", value: \.mountKind) { r in
                        Text(r.mountKind).font(.caption).foregroundStyle(.secondary)
                    }
                    .width(min: 55, ideal: 75)
                    TableColumn("Dirty", value: \.dirtyCount) { r in
                        Text(r.dirtyCount > 0 ? "\(r.dirtyCount)" : "—")
                            .monospacedDigit()
                            .foregroundStyle(r.dirtyCount > 0 ? .orange : .secondary)
                    }
                    .width(min: 45, ideal: 60)
                    TableColumn("Head", value: \.headShort) { r in
                        Text(r.headShort).font(.system(.body, design: .monospaced))
                    }
                    .width(min: 80, ideal: 95)
                    TableColumn("Created", value: \.createdAt) { r in
                        Text(r.createdAgo).foregroundStyle(.secondary)
                    }
                    .width(min: 70, ideal: 95)
                }
                .contextMenu(forSelectionType: WorkspaceRow.ID.self) { ids in
                    if let line = model.lines.first(where: { ids.contains($0.id) }) {
                        LineActions(line: line, closing: $closing)
                    }
                }
                Divider()
                HStack {
                    Text("\(rows.count) of \(model.lines.count) workspaces").foregroundStyle(.secondary)
                    Spacer()
                    Toggle("Dirty only", isOn: $dirtyOnly).toggleStyle(.checkbox)
                    Button("Fork Workspace…") { creating = true }
                        .disabled(model.projects.isEmpty)
                }
                .padding(8)
            }
            .frame(minWidth: 520)
            Group {
                if let line = model.lines.first(where: { $0.id == selection }) {
                    LineDetail(scoped: line, closing: $closing).id(line.id)
                } else {
                    Text("Select a workspace").foregroundStyle(.secondary).frame(maxWidth: .infinity, maxHeight: .infinity)
                }
            }
            .frame(minWidth: 320, idealWidth: 420)
        }
        .searchable(text: $search, prompt: "Filter workspaces")
        .navigationTitle("Workspaces")
        .sheet(isPresented: $creating) {
            ForkWorkspaceSheet(project: model.lines.first(where: { $0.id == selection })?.project ?? model.mainProject)
        }
        .confirmationDialog("Close workspace \(closing?.item.name ?? "")?",
                            isPresented: Binding(get: { closing != nil }, set: { if !$0 { closing = nil } })) {
            if let line = closing {
                Button("Close", role: .destructive) {
                    model.perform("Close \(line.item.name)", ["close", line.item.name], in: [line.project])
                }
                Button("Force Close (Discard Changes)", role: .destructive) {
                    model.perform("Force close \(line.item.name)", ["close", line.item.name, "--force"], in: [line.project])
                }
            }
        } message: {
            Text("layr close removes the workspace folder. Committed snapshots stay in the object pool.")
        }
        .task { if model.lines.isEmpty { await model.refreshLists() } }
    }

    private var rows: [WorkspaceRow] {
        model.lines
            .filter {
                search.isEmpty || $0.item.name.localizedCaseInsensitiveContains(search)
                    || model.label($0.project).localizedCaseInsensitiveContains(search)
            }
            .filter { !dirtyOnly || $0.item.dirtyCount > 0 }
            .map(WorkspaceRow.init)
            .sorted(using: sort)
    }
}

struct WorkspaceRow: Identifiable {
    let line: Scoped<WorkspaceLine>
    var id: String { line.id }
    var name: String { line.item.name }
    var projectName: String { line.project.name + " " + line.project.homeName }
    var mountKind: String { line.item.mount_kind ?? "native" }
    var dirtyCount: Int { line.item.dirtyCount }
    var headShort: String { line.item.mainHead?.short ?? "" }
    var createdAt: Int64 { line.item.created_at ?? 0 }
    var createdAgo: String { line.item.createdDate?.ago ?? "" }
}

struct LineActions: View {
    @Environment(AppModel.self) private var model
    let line: Scoped<WorkspaceLine>
    @Binding var closing: Scoped<WorkspaceLine>?

    var body: some View {
        Button("Show in Finder") { NSWorkspace.shared.activateFileViewerSelecting([URL(fileURLWithPath: line.item.path)]) }
        Button("Open in Terminal") { openTerminal(line.item.path) }
        Button("Copy Path") { copy(line.item.path) }
        if let head = line.item.mainHead { Button("Copy Head") { copy(head) } }
        Divider()
        Button("Save 1 ms Checkpoint") {
            model.perform("Checkpoint \(line.item.name)", ["snap", "--checkpoint"], in: [Target(line.project, line: line.item.name)])
        }
        Button("Close…", role: .destructive) { closing = line }.disabled(line.item.name == "main")
    }
}

func copy(_ text: String) {
    NSPasteboard.general.clearContents()
    NSPasteboard.general.setString(text, forType: .string)
}

func openTerminal(_ path: String) {
    let url = URL(fileURLWithPath: path)
    if let terminal = NSWorkspace.shared.urlForApplication(withBundleIdentifier: "com.apple.Terminal") {
        NSWorkspace.shared.open([url], withApplicationAt: terminal, configuration: NSWorkspace.OpenConfiguration())
    }
}

struct LineDetail: View {
    @Environment(AppModel.self) private var model
    let scoped: Scoped<WorkspaceLine>
    @Binding var closing: Scoped<WorkspaceLine>?
    private var line: WorkspaceLine { scoped.item }
    @State private var status: StatusReport?
    @State private var statusError: String?
    @State private var log = ""

    var body: some View {
        ScrollView {
            VStack(alignment: .leading, spacing: 12) {
                Text(line.name).font(.title2.bold())
                Text("Project \(model.label(scoped.project)) · \(line.mount_kind ?? "native")")
                    .foregroundStyle(.secondary)
                Text(line.path).font(.caption).foregroundStyle(.secondary).textSelection(.enabled)
                HStack {
                    Button("Finder") { NSWorkspace.shared.activateFileViewerSelecting([URL(fileURLWithPath: line.path)]) }
                    Button("Terminal") { openTerminal(line.path) }
                    Button("Checkpoint") {
                        model.perform("Checkpoint \(line.name)", ["snap", "--checkpoint"], in: [Target(scoped.project, line: line.name)])
                    }
                    Spacer()
                    Button("Close…", role: .destructive) { closing = scoped }.disabled(line.name == "main")
                }

                if let heads = line.layer_heads, !heads.isEmpty {
                    GroupBox("Layer Heads") {
                        VStack(alignment: .leading, spacing: 4) {
                            ForEach(heads.keys.sorted(), id: \.self) { k in
                                HStack {
                                    Text(k).bold().frame(width: 80, alignment: .leading)
                                    Text(heads[k]?.short ?? "").font(.system(.callout, design: .monospaced)).textSelection(.enabled)
                                }
                            }
                        }
                        .frame(maxWidth: .infinity, alignment: .leading)
                    }
                }

                if let s = status, !s.overlaps.isEmpty {
                    GroupBox("Overlap Radar") {
                        VStack(alignment: .leading, spacing: 4) {
                            ForEach(s.overlaps.keys.sorted(), id: \.self) { path in
                                let siblings = (s.overlaps[path] ?? []).joined(separator: ", ")
                                HStack(spacing: 6) {
                                    Image(systemName: "exclamationmark.triangle.fill").foregroundStyle(.orange)
                                    Text("\(path) ↔ \(siblings)").font(.system(.callout, design: .monospaced))
                                }
                            }
                        }
                        .frame(maxWidth: .infinity, alignment: .leading)
                    }
                }

                GroupBox("Changes") {
                    VStack(alignment: .leading, spacing: 4) {
                        if let s = status {
                            if s.totalChanges == 0 {
                                Text("Working copy clean.").foregroundStyle(.secondary)
                            }
                            if s.conflictCount > 0 {
                                Text("\(s.conflictCount) conflict(s)").foregroundStyle(.red)
                            }
                            ForEach(Array(s.allChanges.prefix(50).enumerated()), id: \.offset) { _, c in
                                HStack(spacing: 6) {
                                    Text(c.badge)
                                        .font(.system(.caption, design: .monospaced))
                                        .foregroundStyle(c.kind == "Conflicted" ? .red : .primary)
                                        .frame(width: 14)
                                    Text("[\(c.layer)]").font(.system(.caption, design: .monospaced)).foregroundStyle(.secondary)
                                    Text(c.path).font(.system(.callout, design: .monospaced)).lineLimit(1)
                                }
                            }
                            if s.totalChanges > 50 {
                                Text("and \(s.totalChanges - 50) more").foregroundStyle(.secondary)
                            }
                        } else if let statusError {
                            Text(statusError).foregroundStyle(.red).font(.caption)
                        } else {
                            ProgressView().controlSize(.small)
                        }
                    }
                    .frame(maxWidth: .infinity, alignment: .leading)
                }

                GroupBox("History") {
                    Text(log.isEmpty ? "…" : log)
                        .font(.system(.caption, design: .monospaced))
                        .frame(maxWidth: .infinity, alignment: .leading)
                        .textSelection(.enabled)
                }
            }
            .padding(16)
        }
        .task { await load() }
    }

    private func load() async {
        do {
            status = try await Layr.json(StatusReport.self, ["status", "--json"], in: scoped.project, line: line.name, timeout: 60)
        } catch {
            statusError = error.localizedDescription
        }
        let r = await Layr.run(["log", "-n", "20"], in: scoped.project, line: line.name, timeout: 60)
        log = r.ok ? r.text : r.error
    }
}

struct ForkWorkspaceSheet: View {
    @Environment(AppModel.self) private var model
    @Environment(\.dismiss) private var dismiss
    @State var project: ProjectRef?
    @State private var name = ""
    @State private var from = "main"
    @State private var mountCaches = ""
    @State private var noPrivate = false

    private var forkArgs: [String] {
        var args = ["fork", name.isEmpty ? "<name>" : name]
        if !from.isEmpty && from != "main" { args += ["--from", from] }
        if !mountCaches.isEmpty { args += ["--mount", mountCaches] }
        if noPrivate { args.append("--no-private") }
        return args
    }

    var body: some View {
        Form {
            Picker("Project", selection: $project) {
                ForEach(model.projects) { p in Text(model.label(p)).tag(Optional(p)) }
            }
            TextField("Workspace name", text: $name)
            TextField("From (branch, revision, or crash:<id>)", text: $from)
            TextField("Warm caches (--mount, e.g. target)", text: $mountCaches)
            Toggle("Exclude private layers (--no-private)", isOn: $noPrivate)
            Text(Layr.display(forkArgs, home: project?.home, project: project?.name))
                .font(.system(.caption, design: .monospaced)).foregroundStyle(.secondary)
        }
        .formStyle(.grouped)
        .frame(width: 480)
        .toolbar {
            ToolbarItem(placement: .cancellationAction) { Button("Cancel") { dismiss() } }
            ToolbarItem(placement: .confirmationAction) {
                Button("Fork") {
                    dismiss()
                    if let project {
                        model.perform("Fork \(name)", forkArgs, in: [project])
                    }
                }
                .disabled(project == nil || name.isEmpty || name.contains(" "))
            }
        }
    }
}

struct ErrorBanner: View {
    let text: String
    var body: some View {
        Label(text, systemImage: "exclamationmark.triangle.fill")
            .foregroundStyle(.red)
            .frame(maxWidth: .infinity, alignment: .leading)
            .padding(8)
            .background(.red.opacity(0.08))
    }
}
