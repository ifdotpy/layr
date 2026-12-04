// Software updates: the newest layr release on GitHub, and its macOS pkg. The pkg holds layr and this app, and
// brings an older layr in ~/.local/bin (the copy that this app and the daemon take first) to its version. The
// app checks the pkg against its .sha256 file (no file, no install) and opens it in Installer, which asks for
// the admin password.

import AppKit
import CryptoKit
import Foundation

struct Release: Decodable {
    struct Asset: Decodable {
        let name: String
        let browser_download_url: String
    }
    let tag_name: String
    let html_url: String
    let published_at: String?
    let assets: [Asset]

    var version: String { tag_name.hasPrefix("v") ? String(tag_name.dropFirst()) : tag_name }
    var pkg: Asset? { assets.first { $0.name.hasSuffix("-macos-aarch64.pkg") } }
    var pkgSum: Asset? { assets.first { $0.name.hasSuffix("-macos-aarch64.pkg.sha256") } }
}

enum Updates {
    static let repo = "ifdotpy/layr"

    static func latest() async throws -> Release {
        var request = URLRequest(url: URL(string: "https://api.github.com/repos/\(repo)/releases/latest")!)
        request.setValue("application/vnd.github+json", forHTTPHeaderField: "Accept")
        request.setValue("Layr.app", forHTTPHeaderField: "User-Agent")
        let (data, response) = try await URLSession.shared.data(for: request)
        if let http = response as? HTTPURLResponse, http.statusCode != 200 {
            throw NSError(domain: "Updates", code: http.statusCode,
                          userInfo: [NSLocalizedDescriptionKey: "GitHub answered HTTP \(http.statusCode)"])
        }
        return try JSONDecoder().decode(Release.self, from: data)
    }

    /// True when `a` is a newer version than `b` (numeric parts, `0.58.10` > `0.58.9`).
    static func newer(_ a: String, than b: String) -> Bool {
        let pa = a.split(separator: ".").map { Int($0) ?? 0 }, pb = b.split(separator: ".").map { Int($0) ?? 0 }
        for i in 0..<max(pa.count, pb.count) {
            let x = i < pa.count ? pa[i] : 0, y = i < pb.count ? pb[i] : 0
            if x != y { return x > y }
        }
        return false
    }

    /// Downloads the pkg to ~/Downloads, checks its SHA-256 and opens it in Installer.
    static func install(_ release: Release) async throws -> String {
        guard let pkg = release.pkg else { throw message("the release \(release.tag_name) has no macOS pkg") }
        guard let sum = release.pkgSum else { throw message("the release \(release.tag_name) has no \(pkg.name).sha256") }
        let (file, _) = try await URLSession.shared.download(from: URL(string: pkg.browser_download_url)!)
        let downloads = FileManager.default.urls(for: .downloadsDirectory, in: .userDomainMask)[0]
        let target = downloads.appendingPathComponent(pkg.name)
        try? FileManager.default.removeItem(at: target)
        try FileManager.default.moveItem(at: file, to: target)
        let (data, _) = try await URLSession.shared.data(from: URL(string: sum.browser_download_url)!)
        let want = String(decoding: data, as: UTF8.self).split(whereSeparator: \.isWhitespace).first.map(String.init) ?? ""
        let have = SHA256.hash(data: try Data(contentsOf: target)).map { String(format: "%02x", $0) }.joined()
        guard want.lowercased() == have else {
            try? FileManager.default.removeItem(at: target)
            throw message("the SHA-256 of \(pkg.name) does not match its .sha256 file")
        }
        await MainActor.run { _ = NSWorkspace.shared.open(target) }
        return target.path
    }

    static func message(_ text: String) -> NSError {
        NSError(domain: "Updates", code: 1, userInfo: [NSLocalizedDescriptionKey: text])
    }
}
