import XCTest
@testable import Stash

/// Checks the Swift SCRAM client against the server's fixed vector (`auth.rs` cross_platform_vector).
final class ScramTests: XCTestCase {
    private let secret = StashCrypto.passwordHash("hunter2")
    private let salt = Data("stash-test-salt!".utf8)

    func testMatchesServerTestVector() throws {
        let salted = try XCTUnwrap(Scram.saltedPassword(secretHex: secret, salt: salt, iterations: 4096))
        XCTAssertEqual(StashCrypto.hex(salted), "0bb1601797cf803a1e49b4ddff6555237c1788d78d1de5d9018049256933eeb3")
        let msg = Scram.authMessage(serverNonce: "server-nonce", clientNonce: "client-nonce",
                                    saltB64: salt.base64EncodedString(), iterations: 4096)
        XCTAssertEqual(msg, "stash-scram-sha256-v1,server-nonce,client-nonce,c3Rhc2gtdGVzdC1zYWx0IQ==,4096")
        let (proof, sig) = Scram.clientProof(salted: salted, authMessage: msg)
        XCTAssertEqual(proof, "Fnb7lNFidyVkW1wbHkAEvPyKs09g/I04aBQwUNNH8Ig=")
        XCTAssertEqual(sig, "KHi+RJ2dlWxNT/TY3o5jzVp9tb0pWl9XaGqB+C1pFOs=")
    }

    func testLegacyOnlyWhenNotRequired() {
        let legacy = Scram.reply(secretHex: secret, serverNonce: "n", params: nil, knownIds: [], scramRequired: false)
        XCTAssertNotNil(legacy)
        XCTAssertNil(legacy?.expectedServerSignature)
        XCTAssertTrue(legacy!.message.json().contains("\"hash\""))
        // Downgrade after SCRAM was seen → refuse instead of leaking the reusable secret.
        XCTAssertNil(Scram.reply(secretHex: secret, serverNonce: "n", params: nil, knownIds: [], scramRequired: true))
    }

    func testRefusesUnsafeIterationCounts() {
        let s = salt.base64EncodedString()
        XCTAssertNil(Scram.reply(secretHex: secret, serverNonce: "n", params: .init(salt: s, iterations: 4096),
                                 knownIds: [], scramRequired: false))
        XCTAssertNil(Scram.reply(secretHex: secret, serverNonce: "n", params: .init(salt: s, iterations: 50_000_000),
                                 knownIds: [], scramRequired: false))
    }

    func testScramReplyUsesCacheAndSendsNoSecret() throws {
        let p = Scram.Params(salt: salt.base64EncodedString(), iterations: Scram.minIterations)
        var stored = false
        let r = try XCTUnwrap(Scram.reply(secretHex: secret, serverNonce: "n", params: p, knownIds: ["x"],
                                          scramRequired: true,
                                          cachedSalted: { _ in Data(repeating: 7, count: 32) },
                                          storeSalted: { _, _ in stored = true }))
        XCTAssertFalse(stored, "cache hit must not re-derive")
        let json = r.message.json()
        XCTAssertFalse(json.contains("\"hash\""))
        XCTAssertTrue(json.contains("\"proof\""))
        let sig = try XCTUnwrap(r.expectedServerSignature)
        XCTAssertTrue(Scram.signatureMatches(sig, sig))
        XCTAssertFalse(Scram.signatureMatches(sig, "nope"))
        XCTAssertFalse(Scram.signatureMatches(sig, nil))
    }

    func testParsesScramChallengeAndSignedAuthOk() {
        guard case let .challenge(nonce, scram) = ServerMessage.parse(
            #"{"type":"challenge","nonce":"N","scram":{"salt":"c2FsdA==","iterations":600000}}"#) else {
            return XCTFail("not a challenge")
        }
        XCTAssertEqual(nonce, "N")
        XCTAssertEqual(scram, Scram.Params(salt: "c2FsdA==", iterations: 600000))
        guard case let .authOk(sig) = ServerMessage.parse(#"{"type":"auth_ok","server_signature":"U0lH"}"#) else {
            return XCTFail("not auth_ok")
        }
        XCTAssertEqual(sig, "U0lH")
    }
}
