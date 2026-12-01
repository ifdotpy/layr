// Caches: the overlays of a project and the disk use of its lines, like the images and volumes of Docker, with
// layr gc as prune.

import SwiftUI

struct CachesView: View {
    @Environment(AppModel.self) private var model
    @State private var sort = [KeyPathComparator(\DiskUse.unique, order: .reverse)]
    @State private var confirmGC = false

    var body: some View {
        VSplitView {
            VStack(alignment: .leading, spacing: 0) {
                header("Overlays", detail: "\(model.overlays.count) overlays: caches and files with their own readers")
                if let e = model.overlaysError { ErrorBanner(text: e) }
                Table(model.overlays) {
                    TableColumn("Name") { o in Text(o.name).lineLimit(1) }
                    TableColumn("Kind") { o in Text(o.kind ?? "") }.width(min: 50, ideal: 70)
                    TableColumn("Platform") { o in Text(o.platform) }.width(min: 80, ideal: 110)
                    TableColumn("Folder") { o in Text(o.folder ?? "").font(.system(.body, design: .monospaced)) }
                    TableColumn("Mode") { o in Text(o.mode ?? "") }.width(min: 50, ideal: 70)
                    TableColumn("Shown") { o in Image(systemName: o.shown == true ? "eye" : "eye.slash").foregroundStyle(.secondary) }
                        .width(50)
                }
            }
            .frame(minHeight: 160)
            VStack(alignment: .leading, spacing: 0) {
                header("Disk use", detail: total)
                Table(rows, sortOrder: $sort) {
                    TableColumn("Line", value: \.line)
                    TableColumn("Own", value: \.unique) { d in Text(d.unique.bytes).monospacedDigit() }.width(min: 80, ideal: 100)
                    TableColumn("Total", value: \.total) { d in Text(d.total.bytes).monospacedDigit().foregroundStyle(.secondary) }
                        .width(min: 80, ideal: 100)
                    TableColumn("Share") { d in
                        ProgressView(value: Double(d.unique), total: Double(max(maxUnique, 1))).frame(width: 120)
                    }
                    .width(140)
                }
                .contextMenu(forSelectionType: DiskUse.ID.self) { ids in
                    if let path = ids.first {
                        Button("Show in Finder") { NSWorkspace.shared.activateFileViewerSelecting([URL(fileURLWithPath: path)]) }
                        Button("Copy Path") { copy(path) }
                    }
                }
                Divider()
                HStack {
                    if model.diskLoading { ProgressView().controlSize(.small); Text("Measuring…").foregroundStyle(.secondary) }
                    if let free = model.freeSpace { Text("\(free.bytes) free on the disk").foregroundStyle(.secondary) }
                    Spacer()
                    Button("Measure") { Task { await model.refreshDisk() } }.disabled(model.diskLoading)
                    Button("Preview Clean Up") { model.perform("layr gc -n", ["gc", "-n"], project: model.project) }
                    Button("Clean Up…") { confirmGC = true }
                    Menu("More") {
                        Button("Clean Up All Projects") { model.perform("layr gc --all-projects", ["gc", "--all-projects"]) }
                        Button("Repair and Clean Up") { model.perform("layr gc --repair", ["gc", "--repair"], project: model.project) }
                        Button("Check Overlays (fsck --overlays)") { model.perform("layr fsck --overlays", ["fsck", "--overlays"], project: model.project) }
                    }
                    .fixedSize()
                }
                .padding(8)
            }
            .frame(minHeight: 220)
        }
        .navigationTitle("Caches")
        .confirmationDialog("Clean up \(model.project)?", isPresented: $confirmGC) {
            Button("Clean Up", role: .destructive) { model.perform("layr gc", ["gc"], project: model.project) }
        } message: {
            Text("layr gc deletes the states and cache parts that no line, tag or keep holds.")
        }
        .task { if model.disk.isEmpty { await model.refreshDisk() } }
    }

    private var rows: [DiskUse] { model.disk.values.sorted(using: sort) }
    private var maxUnique: Int64 { model.disk.values.map(\.unique).max() ?? 1 }
    private var total: String {
        let own = model.disk.values.map(\.unique).reduce(0, +)
        return model.disk.isEmpty ? "" : "\(own.bytes) of own data in \(model.disk.count) lines"
    }

    private func header(_ title: String, detail: String) -> some View {
        HStack(alignment: .firstTextBaseline) {
            Text(title).font(.headline)
            Text(detail).foregroundStyle(.secondary)
            Spacer()
        }
        .padding(.horizontal, 10).padding(.vertical, 8)
    }
}

extension DiskUse: Identifiable { var id: String { path } }
