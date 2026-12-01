// Machines: the remotes of a project, the machines it knows and their trust, and the copies of the store.

import SwiftUI

struct MachinesView: View {
    @Environment(AppModel.self) private var model

    var body: some View {
        ScrollView {
            VStack(alignment: .leading, spacing: 16) {
                if let e = model.remotesError { ErrorBanner(text: e) }
                if let list = model.remotes {
                    GroupBox("Remotes") {
                        VStack(alignment: .leading, spacing: 6) {
                            ForEach(list.remotes, id: \.name) { r in
                                HStack {
                                    Text(r.name).bold().frame(width: 110, alignment: .leading)
                                    Text(r.url).font(.system(.body, design: .monospaced)).textSelection(.enabled)
                                    Spacer()
                                    // The heads only: the history comes on first read.
                                    Button("Fetch") { model.perform("layr fetch \(r.name) --heads", ["fetch", r.name, "--heads"], project: model.project) }
                                }
                            }
                        }
                        .frame(maxWidth: .infinity, alignment: .leading)
                    }
                    GroupBox("Machines (\(list.machines.count))") {
                        VStack(alignment: .leading, spacing: 4) {
                            ForEach(list.machines.sorted { ($0.current ? 0 : 1, $0.name) < ($1.current ? 0 : 1, $1.name) }) { m in
                                HStack {
                                    Image(systemName: m.trusted ? "checkmark.shield.fill" : "shield.slash")
                                        .foregroundStyle(m.trusted ? .green : .secondary)
                                    Text(m.id.short).font(.system(.body, design: .monospaced)).frame(width: 80, alignment: .leading)
                                    Text(m.name).frame(width: 220, alignment: .leading)
                                    Text(m.current ? "this Mac" : (m.trusted ? "trusted" : "untrusted"))
                                        .foregroundStyle(m.current ? .blue : .secondary)
                                    Spacer()
                                    Button { copy(m.id) } label: { Image(systemName: "doc.on.doc") }.buttonStyle(.borderless)
                                        .help("Copy the machine id")
                                }
                            }
                        }
                        .frame(maxWidth: .infinity, alignment: .leading)
                    }
                    if let copies = list.copies, !copies.isEmpty {
                        GroupBox("Copies of the store") {
                            VStack(alignment: .leading, spacing: 6) {
                                ForEach(copies) { c in
                                    HStack(alignment: .firstTextBaseline) {
                                        Text(c.name ?? c.kind ?? "").bold().frame(width: 110, alignment: .leading)
                                        VStack(alignment: .leading) {
                                            Text(c.address ?? c.id).font(.system(.callout, design: .monospaced))
                                            if let last = c.last {
                                                Text(transfer(last)).font(.caption).foregroundStyle(last.result == "success" ? Color.secondary : Color.red)
                                            }
                                        }
                                        Spacer()
                                        if let m = c.machine { Text(m.short).font(.system(.caption, design: .monospaced)).foregroundStyle(.secondary) }
                                    }
                                }
                            }
                            .frame(maxWidth: .infinity, alignment: .leading)
                        }
                    }
                } else if model.remotesError == nil {
                    ProgressView()
                }
            }
            .padding(20)
        }
        .navigationTitle("Machines")
    }

    private func transfer(_ t: Transfer) -> String {
        var parts = ["last \(t.direction ?? "transfer")"]
        if let d = millis(t.time) { parts.append(d.ago) }
        parts.append(t.result ?? "")
        if let s = t.bytes_sent, s > 0 { parts.append("sent \(s.bytes)") }
        if let r = t.bytes_received, r > 0 { parts.append("received \(r.bytes)") }
        return parts.joined(separator: ", ")
    }
}
