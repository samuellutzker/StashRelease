import Foundation
import CryptoKit
import CommonCrypto

/// Cryptographic helpers matching the server (Rust `auth.rs`) and Android client.
enum StashCrypto {

    /// SHA-256 hex of a password. This is what is stored locally; it's the input to the SCRAM login
    /// (see `Scram`), and only sent as-is to servers that predate SCRAM.
    static func passwordHash(_ password: String) -> String {
        let digest = SHA256.hash(data: Data(password.utf8))
        return hex(digest)
    }

    /// Streamed SHA-256 hex of a file's contents. Returns nil on I/O error.
    static func fileSHA256(at url: URL) -> String? {
        guard let handle = try? FileHandle(forReadingFrom: url) else { return nil }
        defer { try? handle.close() }
        var hasher = SHA256()
        while true {
            let chunk = (try? handle.read(upToCount: 1 << 18)) ?? nil  // 256 KiB
            guard let chunk, !chunk.isEmpty else { break }
            hasher.update(data: chunk)
        }
        return hex(hasher.finalize())
    }

    /// Uppercase colon-separated SHA-256 of a certificate's DER bytes — the value we pin, in the
    /// same format the server logs / the web UI shows.
    static func certFingerprint(_ der: Data) -> String {
        SHA256.hash(data: der).map { String(format: "%02X", $0) }.joined(separator: ":")
    }

    // MARK: - Hex helpers

    static func hex<D: Sequence>(_ bytes: D) -> String where D.Element == UInt8 {
        bytes.map { String(format: "%02x", $0) }.joined()
    }

    static func dataFromHex(_ s: String) -> Data? {
        let chars = Array(s)
        guard chars.count % 2 == 0 else { return nil }
        var data = Data(capacity: chars.count / 2)
        var i = 0
        while i < chars.count {
            guard let byte = UInt8(String(chars[i ... i + 1]), radix: 16) else { return nil }
            data.append(byte)
            i += 2
        }
        return data
    }
}

/// Client side of the server's SCRAM-SHA-256-style sync login (full scheme in `server/src/auth.rs`).
/// The stored secret (lowercase hex SHA-256 of the password) never crosses the wire: we send a
/// per-connection proof, and check the server's signature so an impostor server can't pass as ours.
enum Scram {
    /// Iteration counts we accept from a server. A fake server offering a tiny count would get a
    /// proof that is cheap to brute-force offline; a huge one would just stall us.
    static let minIterations = 100_000
    static let maxIterations = 10_000_000

    struct Params: Equatable {
        let salt: String        // base64
        let iterations: Int
    }

    /// What to send, plus the server signature to expect in auth_ok (nil for a legacy login).
    struct Reply {
        let message: ClientMessage
        let expectedServerSignature: String?
    }

    /// PBKDF2-HMAC-SHA256 over the ASCII hex secret. Slow by design — cache the result.
    static func saltedPassword(secretHex: String, salt: Data, iterations: Int) -> Data? {
        let password = secretHex.trimmingCharacters(in: .whitespaces).lowercased()
        var out = [UInt8](repeating: 0, count: 32)
        let status = salt.withUnsafeBytes { (saltBuf: UnsafeRawBufferPointer) -> Int32 in
            CCKeyDerivationPBKDF(
                CCPBKDFAlgorithm(kCCPBKDF2),
                password, password.utf8.count,
                saltBuf.bindMemory(to: UInt8.self).baseAddress, salt.count,
                CCPseudoRandomAlgorithm(kCCPRFHmacAlgSHA256),
                UInt32(iterations),
                &out, out.count)
        }
        return status == Int32(kCCSuccess) ? Data(out) : nil
    }

    static func authMessage(serverNonce: String, clientNonce: String, saltB64: String, iterations: Int) -> String {
        "stash-scram-sha256-v1,\(serverNonce),\(clientNonce),\(saltB64),\(iterations)"
    }

    private static func hmac(_ key: Data, _ msg: Data) -> Data {
        Data(HMAC<SHA256>.authenticationCode(for: msg, using: SymmetricKey(data: key)))
    }

    /// (ClientProof, expected ServerSignature), both base64.
    static func clientProof(salted: Data, authMessage: String) -> (proof: String, serverSignature: String) {
        let msg = Data(authMessage.utf8)
        let clientKey = hmac(salted, Data("Client Key".utf8))
        let storedKey = Data(SHA256.hash(data: clientKey))
        let clientSig = hmac(storedKey, msg)
        let proof = Data(zip(clientKey, clientSig).map { $0 ^ $1 })
        let serverSig = hmac(hmac(salted, Data("Server Key".utf8)), msg)
        return (proof.base64EncodedString(), serverSig.base64EncodedString())
    }

    static func newNonce() -> String {
        // UInt8.random uses SystemRandomNumberGenerator (cryptographically secure on Apple platforms).
        Data((0..<18).map { _ in UInt8.random(in: .min ... .max) }).base64EncodedString()
    }

    /// Constant-time comparison of two base64 signatures.
    static func signatureMatches(_ expected: String, _ actual: String?) -> Bool {
        guard let actual else { return false }
        let a = Array(expected.utf8), b = Array(actual.utf8)
        guard a.count == b.count else { return false }
        return zip(a, b).reduce(UInt8(0)) { $0 | ($1.0 ^ $1.1) } == 0
    }

    /// The auth reply for a challenge, or nil if we must not answer: the server offers no SCRAM
    /// although `scramRequired` (it supported SCRAM before — a downgrade is what an impostor fishing
    /// for the reusable secret would do), or the parameters are out of range.
    static func reply(secretHex: String, serverNonce: String, params: Params?, knownIds: [String],
                      scramRequired: Bool,
                      cachedSalted: (Params) -> Data? = { _ in nil },
                      storeSalted: (Params, Data) -> Void = { _, _ in }) -> Reply? {
        guard let params else {
            if scramRequired { return nil }
            return Reply(message: .auth(hash: secretHex, knownIds: knownIds), expectedServerSignature: nil)
        }
        guard (minIterations...maxIterations).contains(params.iterations),
              let salt = Data(base64Encoded: params.salt) else { return nil }
        let salted: Data
        if let cached = cachedSalted(params) {
            salted = cached
        } else {
            guard let derived = saltedPassword(secretHex: secretHex, salt: salt, iterations: params.iterations)
            else { return nil }
            storeSalted(params, derived)
            salted = derived
        }
        let clientNonce = newNonce()
        let (proof, serverSig) = clientProof(
            salted: salted,
            authMessage: authMessage(serverNonce: serverNonce, clientNonce: clientNonce,
                                     saltB64: params.salt, iterations: params.iterations))
        return Reply(message: .authScram(clientNonce: clientNonce, proof: proof, knownIds: knownIds),
                     expectedServerSignature: serverSig)
    }
}
