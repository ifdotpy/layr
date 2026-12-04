import ExtensionFoundation
import Foundation
import FSKit

@main
struct LayrFS2Extension: UnaryFileSystemExtension {
    let fileSystem = LayrFS2FileSystem()
}
