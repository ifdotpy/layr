// Queue: the merge queues of all projects, like the builds of Docker. An entry shows why it waits or failed and the
// checks of its state; a failed entry can go into the queue again.

import SwiftUI

struct QueueView: View {
    @Environment(AppModel.self) private var model
    @State private var filter = "pending"
    @State private var mineOnly = false
    @State private var search = ""
    @State private var selection: Scoped<QueueEntry>.ID?

    var body: some View {
        HSplitView {
            VStack(spacing: 0) {
                Picker("", selection: $filter) {
                    Text("Pending (\(count("pending")))").tag("pending")
                    Text("Failed (\(count("failed")))").tag("failed")
                    Text("Done (\(count("done")))").tag("done")
                    Text("All").tag("all")
                }
                .pickerStyle(.segmented)
                .labelsHidden()
                .padding(8)
                ErrorBanners(errors: model.queueErrors)
                Table(rows, selection: $selection) {
                    TableColumn("") { e in StatusIcon(status: e.item.status) }.width(22)
                    TableColumn("Title") { e in
                        Text(e.item.label).lineLimit(1).fontWeight(e.item.mine ? .medium : .regular)
                    }
                    TableColumn("Project") { e in Text(model.label(e.project)).foregroundStyle(.secondary) }.width(min: 70, ideal: 110)
                    TableColumn("Into") { e in Text(e.item.target) }.width(min: 50, ideal: 70)
                    TableColumn("Added") { e in Text(e.item.date.ago).foregroundStyle(.secondary) }.width(min: 70, ideal: 90)
                    TableColumn("Tries") { e in Text(e.item.attempts.map(String.init) ?? "").monospacedDigit() }.width(40)
                }
                .contextMenu(forSelectionType: Scoped<QueueEntry>.ID.self) { ids in
                    if let e = model.queue.first(where: { ids.contains($0.id) }) {
                        Button("Copy Entry ID") { copy(e.item.id) }
                        Button("Copy State ID") { copy(e.item.state) }
                    }
                }
                Divider()
                HStack {
                    Toggle("Only mine", isOn: $mineOnly).toggleStyle(.checkbox)
                    Spacer()
                    Text("\(rows.count) entries").foregroundStyle(.secondary)
                }
                .padding(8)
            }
            .frame(minWidth: 520)
            Group {
                if let e = model.queue.first(where: { $0.id == selection }) {
                    QueueDetail(scoped: e).id(e.id)
                } else {
                    Text("Select an entry").foregroundStyle(.secondary).frame(maxWidth: .infinity, maxHeight: .infinity)
                }
            }
            .frame(minWidth: 340, idealWidth: 420)
        }
        .searchable(text: $search, prompt: "Filter entries")
        .navigationTitle("Queue")
    }

    private func count(_ status: String) -> Int {
        model.queue.filter { $0.item.status == status && (!mineOnly || $0.item.mine) }.count
    }

    private var rows: [Scoped<QueueEntry>] {
        model.queue
            .filter { filter == "all" || $0.item.status == filter }
            .filter { !mineOnly || $0.item.mine }
            .filter {
                search.isEmpty || $0.item.label.localizedCaseInsensitiveContains(search) || $0.item.id.hasPrefix(search)
                    || model.label($0.project).localizedCaseInsensitiveContains(search)
            }
    }
}

struct StatusIcon: View {
    let status: String
    var body: some View {
        switch status {
        case "done": Image(systemName: "checkmark.circle.fill").foregroundStyle(.green)
        case "failed": Image(systemName: "xmark.circle.fill").foregroundStyle(.red)
        case "pending": Image(systemName: "clock").foregroundStyle(.orange)
        default: Image(systemName: "circle.dotted").foregroundStyle(.secondary)
        }
    }
}

struct QueueDetail: View {
    @Environment(AppModel.self) private var model
    let scoped: Scoped<QueueEntry>
    private var entry: QueueEntry { scoped.item }
    @State private var checks = ""
    @State private var requeueing = false
    @State private var removing = false
    @State private var title = ""

    var body: some View {
        ScrollView {
            VStack(alignment: .leading, spacing: 12) {
                HStack(alignment: .top) {
                    StatusIcon(status: entry.status).font(.title2)
                    Text(entry.label).font(.title3.bold()).textSelection(.enabled)
                }
                Grid(alignment: .leading, horizontalSpacing: 12, verticalSpacing: 4) {
                    GridRow { Text("Status").foregroundStyle(.secondary); Text(entry.status) }
                    GridRow { Text("Project").foregroundStyle(.secondary); Text(model.label(scoped.project)) }
                    GridRow { Text("Into").foregroundStyle(.secondary); Text(entry.target) }
                    GridRow { Text("Added").foregroundStyle(.secondary); Text("\(entry.date.formatted()) (\(entry.date.ago))") }
                    GridRow { Text("Entry").foregroundStyle(.secondary); Text(entry.id).font(.system(.caption, design: .monospaced)).textSelection(.enabled) }
                    GridRow { Text("State").foregroundStyle(.secondary); Text(entry.state).font(.system(.caption, design: .monospaced)).textSelection(.enabled) }
                    if let result = entry.result {
                        GridRow { Text("Result").foregroundStyle(.secondary); Text(result.short).font(.system(.body, design: .monospaced)) }
                    }
                }
                if let reason = entry.reason {
                    GroupBox(entry.status == "failed" ? "Why it failed" : "Why it waits") {
                        Text(reason).frame(maxWidth: .infinity, alignment: .leading).textSelection(.enabled)
                    }
                }
                HStack {
                    if entry.status == "failed" {
                        Button("Queue Again…") { title = entry.title ?? ""; requeueing = true }
                    }
                    if entry.status == "pending" {
                        Button("Remove…", role: .destructive) { removing = true }
                    }
                    Button("Copy State") { copy(entry.state) }
                }
                GroupBox("Checks of the state") {
                    Text(checks.isEmpty ? "…" : checks)
                        .font(.system(.caption, design: .monospaced))
                        .frame(maxWidth: .infinity, alignment: .leading)
                        .textSelection(.enabled)
                }
            }
            .padding(16)
        }
        .task {
            let r = await Layr.run(["attestations", entry.state], in: scoped.project, timeout: 120)
            checks = r.ok ? (r.text.isEmpty ? "No attestations yet." : r.text) : r.error
        }
        .sheet(isPresented: $requeueing) {
            Form {
                TextField("Title (Conventional Commits)", text: $title)
                Text("Adds the same state again and pushes the queue to the remote.").foregroundStyle(.secondary)
            }
            .formStyle(.grouped)
            .frame(width: 520)
            .toolbar {
                ToolbarItem(placement: .cancellationAction) { Button("Cancel") { requeueing = false } }
                ToolbarItem(placement: .confirmationAction) {
                    Button("Queue Again") { requeueing = false; model.requeue(scoped, title: title) }.disabled(title.isEmpty)
                }
            }
        }
        .confirmationDialog("Remove this entry from the queue?", isPresented: $removing) {
            Button("Remove", role: .destructive) {
                model.perform("Remove queue entry", ["queue", "remove", entry.id], in: [scoped.project])
            }
        }
    }
}
