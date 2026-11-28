import XCTest
@testable import Stash

/// Store-level behaviour behind the iOS sync fixes: SYNC-2 (offline deletes), PAR-2 (edit merges
/// carry mime/hash/file presence), PAR-5 (links must stay http(s)).
@MainActor
final class SyncFixesTests: XCTestCase {
    private var store: StashStore!
    private let ids = ["__sf_a__", "__sf_b__", "__sf_c__"]

    override func setUp() async throws {
        store = StashStore()
        for id in ids { store.deleteLocal(syncId: id); store.clearTombstone(id) }
    }

    override func tearDown() async throws {
        for id in ids { store.deleteLocal(syncId: id); store.clearTombstone(id) }
        store.onTombstonedEcho = nil
    }

    private func item(_ id: String, type: String = "link", content: String = "https://example.com",
                      updatedAt: Int64 = 1000, mime: String = "", hash: String = "",
                      hasFile: Bool = false) -> SyncItem {
        SyncItem(id: id, title: "t", content: content, type: type, mimeType: mime, isPinned: false,
                 createdAt: 1, updatedAt: updatedAt, hasFile: hasFile, fileHash: hash, thumbnailB64: "")
    }

    // SYNC-2
    func testTombstonedItemIsNotResurrectedAndDeleteIsReasserted() {
        var echoed: [String] = []
        store.onTombstonedEcho = { echoed.append($0) }
        store.localUpsert(item("__sf_a__"))
        store.recordDeleteTombstone("__sf_a__")
        store.deleteLocal(syncId: "__sf_a__")

        XCTAssertFalse(store.mergeRemote(item("__sf_a__", updatedAt: 5000)))
        XCTAssertNil(store.item(syncId: "__sf_a__"), "must stay deleted")
        XCTAssertEqual(echoed, ["__sf_a__"], "delete must be re-sent")

        // The server confirming the delete clears the tombstone.
        store.deleteRemote(syncId: "__sf_a__")
        XCTAssertFalse(store.isTombstoned("__sf_a__"))
    }

    func testTombstonesPersistAndAgeOut() {
        store.recordDeleteTombstone("__sf_b__", at: 1_000)
        XCTAssertTrue(StashStore().isTombstoned("__sf_b__"), "must survive an app restart")
        store.pruneTombstones(maxAgeMs: 500, nowMs: 2_000)
        XCTAssertFalse(store.isTombstoned("__sf_b__"))
    }

    // PAR-2
    func testNewerEditCarriesMimeHashAndNeverRegressesHasFile() {
        store.localUpsert(item("__sf_a__", updatedAt: 100, hasFile: true))
        store.mergeRemote(item("__sf_a__", updatedAt: 200, mime: "video/mp4", hash: "h1", hasFile: false))
        let got = store.item(syncId: "__sf_a__")
        XCTAssertEqual(got?.mimeType, "video/mp4")
        XCTAssertEqual(got?.fileHash, "h1")
        XCTAssertEqual(got?.hasFile, true, "a re-broadcast with has_file=false must not regress it")
    }

    func testFileBecomingAvailableIsLearnedWithoutANewerEdit() {
        store.localUpsert(item("__sf_b__", type: "image", content: "a.jpg", updatedAt: 100))
        XCTAssertTrue(store.mergeRemote(item("__sf_b__", type: "image", content: "a.jpg", updatedAt: 100, hasFile: true)))
        XCTAssertEqual(store.item(syncId: "__sf_b__")?.hasFile, true)
    }

    // PAR-5
    func testNonHttpLinksAreRejected() {
        XCTAssertFalse(store.mergeRemote(item("__sf_c__", content: "javascript:alert(1)")))
        XCTAssertNil(store.item(syncId: "__sf_c__"))
        store.localUpsert(item("__sf_c__", content: "https://ok.example", updatedAt: 100))
        store.mergeRemote(item("__sf_c__", content: "file:///etc/passwd", updatedAt: 200))
        XCTAssertEqual(store.item(syncId: "__sf_c__")?.content, "https://ok.example")
    }
}
