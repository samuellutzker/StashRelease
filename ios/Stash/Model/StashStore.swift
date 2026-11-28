import Foundation
import Combine

/// Local persistence: item metadata in a JSON file, file blobs on disk keyed by syncId.
///
/// First-version storage is deliberately simple (Codable + FileManager, no external deps).
/// A future iteration could move to GRDB/Core Data; the public API here is the seam for that.
@MainActor
final class StashStore: ObservableObject {
    @Published private(set) var items: [SyncItem] = []

    /// Called when mergeRemote deduplicates a server item whose content already exists locally.
    /// The argument is the server's duplicate syncId that should be deleted from the server.
    var onDuplicateSyncId: ((String) -> Void)?

    /// Called when the server sends an item this device deleted (and hasn't had confirmed yet).
    /// The argument is the syncId whose delete should be re-sent instead of resurrecting it.
    var onTombstonedEcho: ((String) -> Void)?

    /// Durable delete tombstones (SYNC-2): syncId → deletion time (epoch ms). A delete made while
    /// offline used to be lost and the item came back on the next sync. Each tombstone is re-sent
    /// on every connect and blocks re-inserting the item until the server confirms the delete
    /// (by replaying it as item_deleted) or it ages out.
    private(set) var tombstones: [String: Int64] = [:]

    private let baseDir: URL
    let filesDir: URL
    let partsDir: URL
    private let linksDir: URL
    private let itemsFile: URL
    private let tombstonesFile: URL

    init() {
        let support = FileManager.default.urls(for: .applicationSupportDirectory, in: .userDomainMask)[0]
        baseDir = support.appendingPathComponent("Stash", isDirectory: true)
        filesDir = baseDir.appendingPathComponent("files", isDirectory: true)
        partsDir = baseDir.appendingPathComponent("parts", isDirectory: true)
        linksDir = baseDir.appendingPathComponent("links", isDirectory: true)
        itemsFile = baseDir.appendingPathComponent("items.json")
        tombstonesFile = baseDir.appendingPathComponent("tombstones.json")
        for dir in [baseDir, filesDir, partsDir, linksDir] {
            try? FileManager.default.createDirectory(at: dir, withIntermediateDirectories: true)
        }
        load()
    }

    // MARK: - File locations

    func fileURL(for id: String) -> URL { filesDir.appendingPathComponent(id) }
    func partURL(for id: String) -> URL { partsDir.appendingPathComponent(id + ".part") }

    /// The stored blob exposed under its real filename + extension. Blobs are saved as `files/<id>`
    /// with no extension, which makes AVFoundation show a black player and Share/QuickLook use the
    /// raw syncId as the name. A cheap hard link (per-item folder so names can't collide) gives us a
    /// URL with the correct name + extension for playback and sharing.
    func namedFileURL(for item: SyncItem) -> URL? {
        let blob = fileURL(for: item.id)
        guard FileManager.default.fileExists(atPath: blob.path) else { return nil }
        let rawName = item.content.isEmpty ? item.id : item.content   // content = original filename
        let name = rawName.replacingOccurrences(of: "/", with: "_")
        let dir = linksDir.appendingPathComponent(item.id, isDirectory: true)
        let dest = dir.appendingPathComponent(name)
        if FileManager.default.fileExists(atPath: dest.path) { return dest }
        try? FileManager.default.createDirectory(at: dir, withIntermediateDirectories: true)
        do { try FileManager.default.linkItem(at: blob, to: dest) }
        catch { try? FileManager.default.copyItem(at: blob, to: dest) }
        return FileManager.default.fileExists(atPath: dest.path) ? dest : blob
    }

    /// Whether this item's file is present on this device. (link/text never have a file.)
    func hasLocalFile(_ item: SyncItem) -> Bool {
        if item.isLinkOrText { return false }
        return FileManager.default.fileExists(atPath: fileURL(for: item.id).path)
    }

    // MARK: - Queries

    func item(syncId: String) -> SyncItem? { items.first { $0.id == syncId } }
    func item(fileHash: String) -> SyncItem? {
        guard !fileHash.isEmpty else { return nil }
        return items.first { $0.fileHash == fileHash }
    }

    // MARK: - Local mutations (user-initiated)

    /// Insert or replace an item created/edited locally and persist. Caller sets updatedAt.
    func localUpsert(_ item: SyncItem) {
        if let idx = items.firstIndex(where: { $0.id == item.id }) {
            items[idx] = item
        } else {
            items.insert(item, at: 0)
        }
        persist()
    }

    func deleteLocal(syncId: String) {
        items.removeAll { $0.id == syncId }
        try? FileManager.default.removeItem(at: fileURL(for: syncId))
        try? FileManager.default.removeItem(at: linksDir.appendingPathComponent(syncId, isDirectory: true))
        persist()
    }

    // MARK: - Remote merges (from the server)

    /// Apply a server item. Inserts if new; updates mutable metadata only if strictly newer
    /// (last-writer-wins, matching the server's updated_at logic). Never overwrites local
    /// file content for file items. Returns true if anything changed.
    @discardableResult
    func mergeRemote(_ remote: SyncItem) -> Bool {
        // Deleted here but not yet confirmed by the server: re-assert the delete, never resurrect.
        if isTombstoned(remote.id) {
            onTombstonedEcho?(remote.id)
            return false
        }
        if let idx = items.firstIndex(where: { $0.id == remote.id }) {
            let local = items[idx]
            guard remote.effectiveUpdatedAt > local.effectiveUpdatedAt else {
                // Not a newer edit, but a file can become available on the server without one
                // (PAR-2: iOS never learned that another device uploaded it).
                if remote.hasFile && !local.hasFile {
                    items[idx].hasFile = true
                    persist()
                    return true
                }
                return false
            }
            var merged = local
            merged.title = remote.title
            merged.isPinned = remote.isPinned
            merged.updatedAt = remote.updatedAt
            if local.isLinkOrText {
                // A link must stay an http(s) URL (PAR-5; same check as on insert).
                if local.type != "link" || remote.content.isHttpURL { merged.content = remote.content }
            }
            if !remote.thumbnailB64.isEmpty { merged.thumbnailB64 = remote.thumbnailB64 }
            // PAR-2: carry the server's mime/hash; file presence never regresses here (a pushed
            // item is re-broadcast with has_file=false even when the server stores the file).
            if !remote.mimeType.isEmpty { merged.mimeType = remote.mimeType }
            if !remote.fileHash.isEmpty { merged.fileHash = remote.fileHash }
            merged.hasFile = local.hasFile || remote.hasFile
            items[idx] = merged
            persist()
            return true
        } else {
            // PAR-5: never insert a link that isn't an http(s) URL (Android has the same guard).
            if remote.type == "link" && !remote.content.isHttpURL { return false }
            // Dedup by file hash (an item we already have under a different syncId). Keep our
            // existing id and signal the caller to delete the server's duplicate — previously we
            // adopted the incoming id, but that caused reappearance after deletion (deleting id B
            // only removed B; the old id A was still on the server and resurfaced on next sync).
            if !remote.fileHash.isEmpty, let existingIdx = items.firstIndex(where: { $0.fileHash == remote.fileHash }) {
                let existingId = items[existingIdx].id
                if !existingId.isEmpty && existingId != remote.id {
                    onDuplicateSyncId?(remote.id)
                }
                persist()
                return true
            }
            items.insert(remote, at: 0)
            persist()
            return true
        }
    }

    func deleteRemote(syncId: String) {
        deleteLocal(syncId: syncId)
        // The server reporting a delete also confirms ours, if we had one pending.
        clearTombstone(syncId)
    }

    // MARK: - Delete tombstones

    func recordDeleteTombstone(_ syncId: String, at nowMs: Int64 = Int64(Date().timeIntervalSince1970 * 1000)) {
        guard !syncId.isEmpty else { return }
        tombstones[syncId] = nowMs
        persistTombstones()
    }

    func clearTombstone(_ syncId: String) {
        guard tombstones.removeValue(forKey: syncId) != nil else { return }
        persistTombstones()
    }

    func isTombstoned(_ syncId: String) -> Bool { tombstones[syncId] != nil }

    /// Drop tombstones older than `maxAgeMs` (the server keeps its own for a year).
    func pruneTombstones(maxAgeMs: Int64, nowMs: Int64 = Int64(Date().timeIntervalSince1970 * 1000)) {
        let before = tombstones.count
        tombstones = tombstones.filter { nowMs - $0.value < maxAgeMs }
        if tombstones.count != before { persistTombstones() }
    }

    func setHasFileFlag(syncId: String, hasFile: Bool) {
        guard let idx = items.firstIndex(where: { $0.id == syncId }) else { return }
        items[idx].hasFile = hasFile
        persist()
    }

    // MARK: - Persistence

    private func load() {
        if let data = try? Data(contentsOf: tombstonesFile),
           let decoded = try? JSONDecoder().decode([String: Int64].self, from: data) {
            tombstones = decoded
        }
        guard let data = try? Data(contentsOf: itemsFile),
              let decoded = try? JSONDecoder().decode([SyncItem].self, from: data) else { return }
        items = decoded
    }

    private func persistTombstones() {
        guard let data = try? JSONEncoder().encode(tombstones) else { return }
        try? data.write(to: tombstonesFile, options: .atomic)
    }

    private func persist() {
        guard let data = try? JSONEncoder().encode(items) else { return }
        try? data.write(to: itemsFile, options: .atomic)
    }
}

extension String {
    /// True for an http:// or https:// URL string (case-insensitive scheme).
    var isHttpURL: Bool {
        let l = lowercased()
        return l.hasPrefix("http://") || l.hasPrefix("https://")
    }
}
