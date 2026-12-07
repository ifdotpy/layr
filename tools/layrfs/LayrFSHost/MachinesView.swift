// Peers & Remotes: Ed25519/X25519 peer identities (`layr trust id`, `layr trust peers`) per home,
// and configured project remotes (`layr trust remote list`) with one-click Pull.

import SwiftUI

struct MachinesView: View {
    @Environment(AppModel.self) private var model

    var body: some View {
        ScrollView {
            VStack(alignment: .leading, spacing: 18) {
                ErrorBanners(errors: model.networkErrors)

                if model.homes.isEmpty && model.networkErrors.isEmpty {
                    ProgressView()
                }

                ForEach(model.homes) { home in
                    homeSection(home)
                }

                ForEach(model.projects) { p in
                    if let list = model.remotes[p.id] {
                        projectSection(p, list)
                    }
                }
            }
            .padding(20)
        }
        .navigationTitle("Peers & Remotes")
        .task { await model.refreshNetwork() }
    }

    @ViewBuilder
    private func homeSection(_ home: FoundHome) -> some View {
        VStack(alignment: .leading, spacing: 8) {
            HStack {
                Text("Peer Mesh · \(home.displayName)").font(.title3.bold())
                Spacer()
                Button("Copy Identity") {
                    if let id = model.peerIdentities[home.path]?.id { copy(id) }
                }
                .disabled(model.peerIdentities[home.path] == nil)
            }

            if let ident = model.peerIdentities[home.path] {
                GroupBox("This Machine") {
                    HStack {
                        Image(systemName: "checkmark.shield.fill").foregroundStyle(.blue)
                        Text(ident.id).font(.system(.body, design: .monospaced)).textSelection(.enabled)
                        Text("· \(ident.name)").foregroundStyle(.secondary)
                        Spacer()
                        Button { copy(ident.id) } label: { Image(systemName: "doc.on.doc") }
                            .buttonStyle(.borderless)
                            .help("Copy peer ID")
                    }
                    .frame(maxWidth: .infinity, alignment: .leading)
                }
            }

            let peers = model.pairedPeers[home.path] ?? []
            GroupBox("Paired Peers (\(peers.count))") {
                VStack(alignment: .leading, spacing: 6) {
                    if peers.isEmpty {
                        Text("No paired peers yet. Use `layr trust invite --role contributor` or `layr trust join`.")
                            .font(.callout).foregroundStyle(.secondary)
                    }
                    ForEach(peers) { peer in
                        HStack {
                            Image(systemName: "checkmark.shield.fill").foregroundStyle(.green)
                            Text(peer.peer_id.short).font(.system(.body, design: .monospaced)).frame(width: 90, alignment: .leading)
                            Text(peer.displayName).frame(width: 160, alignment: .leading)
                            Text(peer.capsSummary.isEmpty ? "no caps" : peer.capsSummary)
                                .font(.caption).foregroundStyle(.secondary)
                            Spacer()
                            if let dt = unixSeconds(peer.added_at) {
                                Text(dt.ago).font(.caption).foregroundStyle(.secondary)
                            }
                            Button { copy(peer.peer_id) } label: { Image(systemName: "doc.on.doc") }
                                .buttonStyle(.borderless)
                                .help("Copy peer ID")
                        }
                    }
                }
                .frame(maxWidth: .infinity, alignment: .leading)
            }
        }
    }

    @ViewBuilder
    private func projectSection(_ p: ProjectRef, _ list: [NamedRemote]) -> some View {
        VStack(alignment: .leading, spacing: 8) {
            Text("Remotes · \(model.label(p))").font(.title3.bold())
            GroupBox("Configured Remotes (\(list.count))") {
                VStack(alignment: .leading, spacing: 8) {
                    if list.isEmpty {
                        Text("No remotes configured.").font(.callout).foregroundStyle(.secondary)
                    }
                    ForEach(list) { r in
                        HStack {
                            Text(r.name).bold().frame(width: 95, alignment: .leading)
                            VStack(alignment: .leading, spacing: 2) {
                                Text(r.config.url).font(.system(.body, design: .monospaced)).textSelection(.enabled)
                                let layers = (r.config.layers ?? []).joined(separator: ", ")
                                let caches = r.config.caches ?? "default"
                                HStack(spacing: 4) {
                                    Text("layers: \(layers.isEmpty ? "main" : layers) · caches: \(caches)")
                                        .foregroundStyle(.secondary)
                                    if r.config.sync == "continuous" {
                                        Text("· sync: continuous")
                                            .foregroundStyle(.green)
                                    }
                                }
                                .font(.caption)
                            }
                            Spacer()
                            Button("Pull") {
                                model.perform("layr pull \(r.name)", ["pull", r.name], in: [p])
                            }
                        }
                    }
                }
                .frame(maxWidth: .infinity, alignment: .leading)
            }
        }
    }
}
