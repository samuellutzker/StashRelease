package com.stashapp.sync

import java.security.MessageDigest
import java.security.SecureRandom
import java.util.Base64
import javax.crypto.Mac
import javax.crypto.SecretKeyFactory
import javax.crypto.spec.PBEKeySpec
import javax.crypto.spec.SecretKeySpec

/**
 * Client side of the server's SCRAM-SHA-256-style sync login (see `server/src/auth.rs` for the
 * full scheme). The password secret we store — the lowercase hex SHA-256 of the password — never
 * crosses the wire: we send a per-connection proof instead, and check the server's signature so an
 * impostor server can't pass itself off as the real one.
 *
 * Pure JVM code (no Android APIs), so it is unit-tested directly against the server's test vector.
 */
object Scram {
    /** Lowest/highest PBKDF2 iteration count we accept from a server (see auth.rs for why). */
    const val MIN_ITERATIONS = 100_000
    const val MAX_ITERATIONS = 10_000_000

    private const val AUTH_MESSAGE_PREFIX = "stash-scram-sha256-v1"
    private val rng = SecureRandom()

    /** SCRAM parameters from the server's challenge. */
    data class Params(val salt: String, val iterations: Int)

    /** What to send, plus the server signature to expect back in auth_ok. */
    data class Reply(val json: String, val expectedServerSignature: String?)

    /** PBKDF2-HMAC-SHA256 over the ASCII hex secret. Slow by design — cache the result. */
    fun saltedPassword(secretHex: String, salt: ByteArray, iterations: Int): ByteArray {
        val spec = PBEKeySpec(secretHex.trim().lowercase().toCharArray(), salt, iterations, 256)
        try {
            return SecretKeyFactory.getInstance("PBKDF2WithHmacSHA256").generateSecret(spec).encoded
        } finally {
            spec.clearPassword()
        }
    }

    fun authMessage(serverNonce: String, clientNonce: String, saltB64: String, iterations: Int) =
        "$AUTH_MESSAGE_PREFIX,$serverNonce,$clientNonce,$saltB64,$iterations"

    private fun hmac(key: ByteArray, msg: ByteArray): ByteArray =
        Mac.getInstance("HmacSHA256").run { init(SecretKeySpec(key, "HmacSHA256")); doFinal(msg) }

    /** (ClientProof, expected ServerSignature) as base64. */
    fun clientProof(salted: ByteArray, authMessage: String): Pair<String, String> {
        val msg = authMessage.toByteArray(Charsets.UTF_8)
        val clientKey = hmac(salted, "Client Key".toByteArray())
        val storedKey = MessageDigest.getInstance("SHA-256").digest(clientKey)
        val clientSig = hmac(storedKey, msg)
        val proof = ByteArray(clientKey.size) { (clientKey[it].toInt() xor clientSig[it].toInt()).toByte() }
        val serverSig = hmac(hmac(salted, "Server Key".toByteArray()), msg)
        val b64 = Base64.getEncoder()
        return b64.encodeToString(proof) to b64.encodeToString(serverSig)
    }

    fun newNonce(): String = ByteArray(18).also { rng.nextBytes(it) }.let { Base64.getEncoder().encodeToString(it) }

    /** Constant-time comparison of two base64 signatures. */
    fun signatureMatches(expected: String, actual: String?): Boolean =
        actual != null && MessageDigest.isEqual(expected.toByteArray(), actual.toByteArray())

    /**
     * Build the auth reply for a challenge, or null if we must not answer:
     *  - the server offers no SCRAM although [scramRequired] (it proved SCRAM support before —
     *    a downgrade like this is what an impostor fishing for the reusable secret would do), or
     *  - the iteration count is outside [MIN_ITERATIONS]..[MAX_ITERATIONS].
     *
     * [cachedSalted] / [storeSalted] let the caller persist SaltedPassword per (salt, iterations),
     * so the expensive PBKDF2 runs once per device rather than on every connect.
     */
    fun reply(
        secretHex: String,
        serverNonce: String,
        params: Params?,
        knownIds: List<String>,
        scramRequired: Boolean,
        cachedSalted: (Params) -> ByteArray? = { null },
        storeSalted: (Params, ByteArray) -> Unit = { _, _ -> },
    ): Reply? {
        if (params == null) {
            if (scramRequired) return null
            return Reply(ClientMsg.auth(secretHex, knownIds), null)
        }
        if (params.iterations !in MIN_ITERATIONS..MAX_ITERATIONS) return null
        val salt = runCatching { Base64.getDecoder().decode(params.salt) }.getOrNull() ?: return null
        val salted = cachedSalted(params) ?: saltedPassword(secretHex, salt, params.iterations)
            .also { storeSalted(params, it) }
        val clientNonce = newNonce()
        val (proof, serverSig) = clientProof(salted, authMessage(serverNonce, clientNonce, params.salt, params.iterations))
        return Reply(ClientMsg.authScram(clientNonce, proof, knownIds), serverSig)
    }
}
