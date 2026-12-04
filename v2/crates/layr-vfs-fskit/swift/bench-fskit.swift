// bench-fskit.swift — Standalone Swift -> C ABI -> Rust ProjectVfs benchmark & selftest.
//
// Populates a real 5,000-file Git tree in an ObjectPool and exercises `liblayr_vfs_fskit.a`
// directly through `include/layr_vfs_fskit.h` on macOS arm64.
//
// Build & run example:
//   swiftc -O -warnings-as-errors \
//     -sdk "$(xcrun --sdk macosx --show-sdk-path)" \
//     -target arm64-apple-macosx27.0 \
//     -import-objc-header include/layr_vfs_fskit.h \
//     swift/bench-fskit.swift \
//     -L /tmp/layr-v2-target/release -llayr_vfs_fskit -lz -lc++ -liconv \
//     -o /tmp/layr2-fskit-dd/bench-fskit
//   /tmp/layr2-fskit-dd/bench-fskit

import CryptoKit
import Darwin
import Foundation
import zlib

// MARK: - Timing & Assertions

@inline(__always)
func nowNanos() -> UInt64 {
    DispatchTime.now().uptimeNanoseconds
}

func msSince(_ startNanos: UInt64) -> Double {
    Double(nowNanos() - startNanos) / 1_000_000.0
}

func fail(_ message: String) -> Never {
    fputs("FAIL: \(message)\n", stderr)
    exit(1)
}

func expect(_ condition: Bool, _ message: String) {
    if !condition { fail(message) }
}

func expectRC(_ rc: Int32, expected: Int32 = 0, _ context: String) {
    if rc != expected {
        fail("\(context): expected rc=\(expected), got rc=\(rc)")
    }
}

// MARK: - Direct Loose Git Object Pool Writer

struct GitOid {
    let raw: [UInt8]
    let hex: String
}

func zlibCompress(_ input: Data) -> Data {
    var destLen = uLongf(compressBound(uLong(input.count)))
    var dest = Data(count: Int(destLen))
    let rc: Int32 = input.withUnsafeBytes { srcBuf in
        dest.withUnsafeMutableBytes { dstBuf in
            compress2(
                dstBuf.baseAddress!.assumingMemoryBound(to: Bytef.self),
                &destLen,
                srcBuf.baseAddress!.assumingMemoryBound(to: Bytef.self),
                uLong(input.count),
                Z_BEST_SPEED
            )
        }
    }
    expect(rc == Z_OK, "zlib compress2 failed with rc=\(rc)")
    dest.count = Int(destLen)
    return dest
}

func writeLooseGitObject(gitDir: URL, kind: String, body: Data) -> GitOid {
    var payload = Data("\(kind) \(body.count)\0".utf8)
    payload.append(body)
    let digest = Array(Insecure.SHA1.hash(data: payload))
    let hex = digest.map { String(format: "%02x", $0) }.joined()

    let bucket = String(hex.prefix(2))
    let rest = String(hex.dropFirst(2))
    let objPath = gitDir.appendingPathComponent(bucket).appendingPathComponent(rest)

    if !FileManager.default.fileExists(atPath: objPath.path) {
        let compressed = zlibCompress(payload)
        do {
            try compressed.write(to: objPath, options: .atomic)
        } catch {
            fail("write loose git object \(objPath.path): \(error)")
        }
    }
    return GitOid(raw: digest, hex: hex)
}

struct GitTreeEntrySpec {
    let modeString: String
    let name: String
    let oid: GitOid
}

func encodeGitTree(_ entries: [GitTreeEntrySpec]) -> Data {
    // Canonical Git tree ordering (directories compare as if suffixed with '/').
    let sorted = entries.sorted { a, b in
        let aBytes = Array(a.name.utf8)
        let bBytes = Array(b.name.utf8)
        let n = min(aBytes.count, bBytes.count)
        for i in 0..<n {
            if aBytes[i] != bBytes[i] { return aBytes[i] < bBytes[i] }
        }
        let aNext: UInt8? = aBytes.count > n ? aBytes[n] : (a.modeString == "40000" ? UInt8(ascii: "/") : nil)
        let bNext: UInt8? = bBytes.count > n ? bBytes[n] : (b.modeString == "40000" ? UInt8(ascii: "/") : nil)
        switch (aNext, bNext) {
        case (nil, nil): return false
        case (nil, _): return true
        case (_, nil): return false
        case let (x?, y?): return x < y
        }
    }

    var out = Data()
    out.reserveCapacity(sorted.count * 40)
    for e in sorted {
        out.append(contentsOf: "\(e.modeString) \(e.name)".utf8)
        out.append(0)
        out.append(contentsOf: e.oid.raw)
    }
    return out
}

func populate5000FileGitTree(objectsRoot: URL, dirCount: Int, filesPerDir: Int) -> GitOid {
    let fm = FileManager.default
    let gitDir = objectsRoot.appendingPathComponent("git")
    do {
        try fm.createDirectory(at: gitDir, withIntermediateDirectories: true)
        for i in 0..<256 {
            let bucket = String(format: "%02x", i)
            try fm.createDirectory(at: gitDir.appendingPathComponent(bucket), withIntermediateDirectories: true)
        }
    } catch {
        fail("create git object buckets: \(error)")
    }

    var rootEntries: [GitTreeEntrySpec] = []
    rootEntries.reserveCapacity(dirCount)

    for d in 0..<dirCount {
        let dirName = String(format: "dir_%02d", d)
        var fileEntries: [GitTreeEntrySpec] = []
        fileEntries.reserveCapacity(filesPerDir)

        for f in 0..<filesPerDir {
            let fileName = String(format: "file_%03d.txt", f)
            let body = Data("layr-vfs-fskit benchmark payload \(dirName)/\(fileName)\n".utf8)
            let blobOid = writeLooseGitObject(gitDir: gitDir, kind: "blob", body: body)
            fileEntries.append(GitTreeEntrySpec(modeString: "100644", name: fileName, oid: blobOid))
        }

        let subTreeOid = writeLooseGitObject(gitDir: gitDir, kind: "tree", body: encodeGitTree(fileEntries))
        rootEntries.append(GitTreeEntrySpec(modeString: "40000", name: dirName, oid: subTreeOid))
    }

    return writeLooseGitObject(gitDir: gitDir, kind: "tree", body: encodeGitTree(rootEntries))
}

// MARK: - C ABI Helpers

func withName<R>(_ s: String, _ body: (UnsafePointer<CChar>?, Int) -> R) -> R {
    let utf8 = Array(s.utf8)
    return utf8.withUnsafeBytes { raw in
        body(raw.bindMemory(to: CChar.self).baseAddress, raw.count)
    }
}

func vfsLookup(_ h: OpaquePointer, parentIno: UInt64, name: String) -> (Int32, LayrVfsAttr) {
    var attr = LayrVfsAttr()
    let rc = withName(name) { ptr, len in
        layr_vfs_lookup(h, parentIno, ptr, len, &attr)
    }
    return (rc, attr)
}

func vfsReadAllEntries(_ h: OpaquePointer, dirIno: UInt64, batchSize: Int = 128) -> [LayrVfsDirEntry] {
    var result: [LayrVfsDirEntry] = []
    var buf = [LayrVfsDirEntry](repeating: LayrVfsDirEntry(), count: batchSize)
    var cookie: UInt64 = 0
    var verifier: UInt64 = 0

    while true {
        var outVer: UInt64 = 0
        var outCount = 0
        var outEof: UInt8 = 0
        let rc = layr_vfs_readdir(h, dirIno, cookie, verifier, &outVer, &buf, batchSize, &outCount, &outEof)
        expectRC(rc, "layr_vfs_readdir(dirIno=\(dirIno), cookie=\(cookie))")
        verifier = outVer
        for i in 0..<outCount {
            result.append(buf[i])
            cookie = buf[i].cookie
        }
        if outEof != 0 || outCount == 0 {
            break
        }
    }
    return result
}

func entryName(_ entry: LayrVfsDirEntry) -> String {
    var copy = entry
    let len = Int(copy.name_len)
    return withUnsafeBytes(of: &copy.name) { raw in
        String(decoding: raw.prefix(len), as: UTF8.self)
    }
}

func vfsReadFile(_ h: OpaquePointer, ino: UInt64, maxBytes: Int = 4096) -> Data {
    var buf = [UInt8](repeating: 0, count: maxBytes)
    var outRead = 0
    let rc = layr_vfs_read(h, ino, 0, &buf, maxBytes, &outRead)
    expectRC(rc, "layr_vfs_read(ino=\(ino))")
    return Data(buf.prefix(outRead))
}

struct WalkStats {
    let dirCount: Int
    let fileCount: Int
    let totalBytes: UInt64
    let elapsedMs: Double
    var filesPerSec: Double {
        elapsedMs > 0 ? (Double(fileCount) / (elapsedMs / 1000.0)) : 0
    }
}

func walkTree(_ h: OpaquePointer, rootIno: UInt64) -> WalkStats {
    let t0 = nowNanos()
    var dirCount = 0
    var fileCount = 0
    var totalBytes: UInt64 = 0

    let topEntries = vfsReadAllEntries(h, dirIno: rootIno)
    for dEntry in topEntries {
        let dName = entryName(dEntry)
        let (drc, dAttr) = vfsLookup(h, parentIno: rootIno, name: dName)
        expectRC(drc, "lookup dir \(dName)")
        var dStat = LayrVfsAttr()
        expectRC(layr_vfs_getattr(h, dAttr.ino, &dStat), "getattr dir \(dName)")
        expect(dStat.file_type == LAYR_VFS_TYPE_DIRECTORY, "expected directory for \(dName)")
        dirCount += 1

        let fileEntries = vfsReadAllEntries(h, dirIno: dAttr.ino)
        for fEntry in fileEntries {
            let fName = entryName(fEntry)
            let (frc, fAttr) = vfsLookup(h, parentIno: dAttr.ino, name: fName)
            expectRC(frc, "lookup file \(dName)/\(fName)")
            var fStat = LayrVfsAttr()
            expectRC(layr_vfs_getattr(h, fAttr.ino, &fStat), "getattr file \(dName)/\(fName)")
            expect(fStat.file_type == LAYR_VFS_TYPE_REGULAR, "expected regular file for \(dName)/\(fName)")
            fileCount += 1
            totalBytes &+= fStat.size
        }
    }

    let elapsed = msSince(t0)
    return WalkStats(dirCount: dirCount, fileCount: fileCount, totalBytes: totalBytes, elapsedMs: elapsed)
}

// MARK: - Main Benchmark & Selftest

let dirCount = 50
let filesPerDir = 100
let totalFiles = dirCount * filesPerDir
let baselineMtime: Int64 = 1_700_000_000
let lowerDefaultMtime: Int64 = 1_699_999_000

let fm = FileManager.default
let benchRoot = URL(fileURLWithPath: "/tmp/layr-vfs-fskit-bench-\(getpid())")
try? fm.removeItem(at: benchRoot)
do {
    try fm.createDirectory(at: benchRoot, withIntermediateDirectories: true)
} catch {
    fail("create benchRoot: \(error)")
}
defer {
    try? fm.removeItem(at: benchRoot)
}

let objectsRoot = benchRoot.appendingPathComponent("objects")
let projectDir = benchRoot.appendingPathComponent("bench-project")
let mainLineDir = benchRoot.appendingPathComponent("line-main")
let forkLineDir = benchRoot.appendingPathComponent("line-fork-1")
try! fm.createDirectory(at: projectDir, withIntermediateDirectories: true)

print("=== layr-vfs-fskit macOS arm64 Swift->C->Rust Benchmark & Selftest ===")
print("Config: \(dirCount) dirs x \(filesPerDir) files = \(totalFiles) Git-backed files")

let tPop = nowNanos()
let rootTreeOid = populate5000FileGitTree(objectsRoot: objectsRoot, dirCount: dirCount, filesPerDir: filesPerDir)
let popMs = msSince(tPop)
print(String(format: "[setup] Populated %d-file Git tree in ObjectPool: root=%@ (%.2f ms)",
             totalFiles, rootTreeOid.hex, popMs))

guard let handle = layr_vfs_project_open(objectsRoot.path, projectDir.path, baselineMtime) else {
    fail("layr_vfs_project_open returned NULL")
}
defer {
    layr_vfs_project_close(handle)
}

let layersJSON = """
[{"kind":"git","name":"main","root_tree":"\(rootTreeOid.hex)","default_mtime":\(lowerDefaultMtime)}]
"""

// (a) layr_vfs_add_line startup latency for 5,000-file repo
let tAdd = nowNanos()
let addRC = layr_vfs_add_line(handle, "main", mainLineDir.path, layersJSON, baselineMtime)
let addLineMs = msSince(tAdd)
expectRC(addRC, "layr_vfs_add_line(main)")
print(String(format: "[a] layr_vfs_add_line (5,000-file repo):      %.3f ms", addLineMs))

// Resolve /lines/main
let (linesRC, linesAttr) = vfsLookup(handle, parentIno: LAYR_VFS_PROJECT_ROOT_INO, name: "lines")
expectRC(linesRC, "lookup /lines")
expect(linesAttr.ino == LAYR_VFS_LINES_DIR_INO, "expected LAYR_VFS_LINES_DIR_INO")

let (mainRC, mainAttr) = vfsLookup(handle, parentIno: linesAttr.ino, name: "main")
expectRC(mainRC, "lookup /lines/main")

// (b) Full 5,000-file readdir + lookup + getattr walk (cold + warm)
let coldWalk = walkTree(handle, rootIno: mainAttr.ino)
expect(coldWalk.dirCount == dirCount, "cold walk dirCount=\(coldWalk.dirCount), expected \(dirCount)")
expect(coldWalk.fileCount == totalFiles, "cold walk fileCount=\(coldWalk.fileCount), expected \(totalFiles)")

let warmWalk = walkTree(handle, rootIno: mainAttr.ino)
expect(warmWalk.dirCount == dirCount, "warm walk dirCount=\(warmWalk.dirCount), expected \(dirCount)")
expect(warmWalk.fileCount == totalFiles, "warm walk fileCount=\(warmWalk.fileCount), expected \(totalFiles)")

print(String(format: "[b] Full 5,000-file walk (cold):              %.2f ms (%.0f files/sec, %llu bytes)",
             coldWalk.elapsedMs, coldWalk.filesPerSec, coldWalk.totalBytes))
print(String(format: "[b] Full 5,000-file walk (warm):              %.2f ms (%.0f files/sec, %llu bytes)",
             warmWalk.elapsedMs, warmWalk.filesPerSec, warmWalk.totalBytes))

// Verify sample read of lower Git file
let (d0RC, d0Attr) = vfsLookup(handle, parentIno: mainAttr.ino, name: "dir_00")
expectRC(d0RC, "lookup dir_00")
let (f0RC, f0Attr) = vfsLookup(handle, parentIno: d0Attr.ino, name: "file_000.txt")
expectRC(f0RC, "lookup dir_00/file_000.txt")
let expectedPayload = Data("layr-vfs-fskit benchmark payload dir_00/file_000.txt\n".utf8)
let actualPayload = vfsReadFile(handle, ino: f0Attr.ino)
expect(actualPayload == expectedPayload, "read payload mismatch on dir_00/file_000.txt")

// (c) layr_vfs_checkpoint + unlink 100 files + layr_vfs_rollback latency
var epoch: UInt64 = 0
let tCkpt = nowNanos()
expectRC(layr_vfs_checkpoint(handle, "main", "before-unlink-100", &epoch), "layr_vfs_checkpoint")
let ckptMs = msSince(tCkpt)

let tUnlink = nowNanos()
for f in 0..<filesPerDir {
    let fname = String(format: "file_%03d.txt", f)
    let rc = withName(fname) { ptr, len in
        layr_vfs_unlink(handle, d0Attr.ino, ptr, len)
    }
    expectRC(rc, "unlink dir_00/\(fname)")
}
let unlinkMs = msSince(tUnlink)

// Verify all 100 files are hidden (-ENOENT)
for f in 0..<filesPerDir {
    let fname = String(format: "file_%03d.txt", f)
    let (rc, _) = vfsLookup(handle, parentIno: d0Attr.ino, name: fname)
    expectRC(rc, expected: -ENOENT, "lookup unlinked dir_00/\(fname)")
}

let tRollback = nowNanos()
expectRC(layr_vfs_rollback(handle, "main", epoch), "layr_vfs_rollback")
let rollbackMs = msSince(tRollback)

// Rollback resets non-root inodes in the slab, so re-resolve dir_00 from the line root.
let (d0AfterRC, d0AfterAttr) = vfsLookup(handle, parentIno: mainAttr.ino, name: "dir_00")
expectRC(d0AfterRC, "re-lookup dir_00 after rollback")

// Verify all 100 files are restored and readable
for f in 0..<filesPerDir {
    let fname = String(format: "file_%03d.txt", f)
    let (rc, attr) = vfsLookup(handle, parentIno: d0AfterAttr.ino, name: fname)
    expectRC(rc, "lookup restored dir_00/\(fname)")
    if f == 0 || f == filesPerDir - 1 {
        let data = vfsReadFile(handle, ino: attr.ino)
        let exp = Data("layr-vfs-fskit benchmark payload dir_00/\(fname)\n".utf8)
        expect(data == exp, "restored file content mismatch for dir_00/\(fname)")
    }
}

print(String(format: "[c] layr_vfs_checkpoint:                      %.3f ms (epoch=%llu)", ckptMs, epoch))
print(String(format: "[c] unlink 100 files (dir_00/*):              %.3f ms", unlinkMs))
print(String(format: "[c] layr_vfs_rollback (100 files restored):   %.3f ms", rollbackMs))

// (d) layr_vfs_fork_line CoW line fork latency
let tFork = nowNanos()
let forkRC = layr_vfs_fork_line(handle, "main", "fork-1", forkLineDir.path)
let forkMs = msSince(tFork)
expectRC(forkRC, "layr_vfs_fork_line")

let (forkRootRC, forkRootAttr) = vfsLookup(handle, parentIno: linesAttr.ino, name: "fork-1")
expectRC(forkRootRC, "lookup /lines/fork-1")
let (forkD0RC, forkD0Attr) = vfsLookup(handle, parentIno: forkRootAttr.ino, name: "dir_00")
expectRC(forkD0RC, "lookup /lines/fork-1/dir_00")
let (forkF0RC, forkF0Attr) = vfsLookup(handle, parentIno: forkD0Attr.ino, name: "file_000.txt")
expectRC(forkF0RC, "lookup /lines/fork-1/dir_00/file_000.txt")
expect(vfsReadFile(handle, ino: forkF0Attr.ino) == expectedPayload, "fork-1 lower file read mismatch")

// Verify CoW isolation: create file in fork-1, ensure absent in main
var forkOnlyAttr = LayrVfsAttr()
let createForkRC = withName("fork_only.txt") { ptr, len in
    layr_vfs_create(handle, forkRootAttr.ino, ptr, len, 0o644, &forkOnlyAttr)
}
expectRC(createForkRC, "create fork_only.txt in fork-1")
let (absentInMainRC, _) = vfsLookup(handle, parentIno: mainAttr.ino, name: "fork_only.txt")
expectRC(absentInMainRC, expected: -ENOENT, "fork_only.txt must not leak into main")

print(String(format: "[d] layr_vfs_fork_line (CoW 5,000-file line): %.3f ms (verified read + CoW isolation)", forkMs))

// (e) Deterministic mtime invariant check (lower <= baseline < upper)
let (d1RC, d1Attr) = vfsLookup(handle, parentIno: mainAttr.ino, name: "dir_01")
expectRC(d1RC, "lookup dir_01")
let (lowerRC, lowerAttr) = vfsLookup(handle, parentIno: d1Attr.ino, name: "file_000.txt")
expectRC(lowerRC, "lookup lower dir_01/file_000.txt")

var upperAttr = LayrVfsAttr()
let createUpperRC = withName("upper_mtime_probe.txt") { ptr, len in
    layr_vfs_create(handle, mainAttr.ino, ptr, len, 0o644, &upperAttr)
}
expectRC(createUpperRC, "create upper_mtime_probe.txt")
let upperData = Array("upper write\n".utf8)
var upperWritten = 0
let writeUpperRC = upperData.withUnsafeBytes { raw in
    layr_vfs_write(handle, upperAttr.ino, 0, raw.baseAddress!.assumingMemoryBound(to: UInt8.self), raw.count, &upperWritten)
}
expectRC(writeUpperRC, "write upper_mtime_probe.txt")
var upperStat = LayrVfsAttr()
expectRC(layr_vfs_getattr(handle, upperAttr.ino, &upperStat), "getattr upper_mtime_probe.txt")

expect(
    lowerAttr.mtime_sec <= baselineMtime && baselineMtime < upperStat.mtime_sec,
    "mtime invariant violated: lower=\(lowerAttr.mtime_sec), baseline=\(baselineMtime), upper=\(upperStat.mtime_sec)"
)

// Also check copy-up mutation promotes mtime strictly above baseline
let (copyUpRC, copyUpOrig) = vfsLookup(handle, parentIno: d1Attr.ino, name: "file_001.txt")
expectRC(copyUpRC, "lookup dir_01/file_001.txt")
expect(copyUpOrig.mtime_sec <= baselineMtime, "pre-copy-up mtime must be <= baseline")
var copyUpWritten = 0
let writeCopyUpRC = upperData.withUnsafeBytes { raw in
    layr_vfs_write(handle, copyUpOrig.ino, 0, raw.baseAddress!.assumingMemoryBound(to: UInt8.self), raw.count, &copyUpWritten)
}
expectRC(writeCopyUpRC, "copy-up write dir_01/file_001.txt")
var copyUpAfter = LayrVfsAttr()
expectRC(layr_vfs_getattr(handle, copyUpOrig.ino, &copyUpAfter), "getattr post-copy-up dir_01/file_001.txt")
expect(
    copyUpAfter.mtime_sec > baselineMtime,
    "post-copy-up mtime (\(copyUpAfter.mtime_sec)) must be > baseline (\(baselineMtime))"
)

print("[e] Deterministic mtime invariant:            PASS (lower=\(lowerAttr.mtime_sec) <= baseline=\(baselineMtime) < upper=\(upperStat.mtime_sec), copy-up=\(copyUpAfter.mtime_sec))")

// Sanity check statfs & reclaim
var st = LayrVfsStatFs()
expectRC(layr_vfs_statfs(handle, &st), "layr_vfs_statfs")
expect(st.bsize >= 4096, "statfs bsize invalid")
expectRC(layr_vfs_reclaim(handle, upperAttr.ino, 1), "layr_vfs_reclaim")

print("ALL CHECKS PASSED")
