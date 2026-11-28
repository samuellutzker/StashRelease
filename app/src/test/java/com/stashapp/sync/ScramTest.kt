package com.stashapp.sync

import org.json.JSONObject
import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertNotNull
import org.junit.Assert.assertNull
import org.junit.Assert.assertTrue
import org.junit.Test
import java.util.Base64

/** Checks the Kotlin SCRAM client against the server's fixed vector (`auth.rs` cross_platform_vector). */
class ScramTest {
    private val secret = SyncSettings.hashPassword("hunter2")
    private val salt = "stash-test-salt!".toByteArray()

    @Test fun matchesServerTestVector() {
        val salted = Scram.saltedPassword(secret, salt, 4096)
        assertEquals("0bb1601797cf803a1e49b4ddff6555237c1788d78d1de5d9018049256933eeb3",
            salted.joinToString("") { "%02x".format(it) })
        val saltB64 = Base64.getEncoder().encodeToString(salt)
        val msg = Scram.authMessage("server-nonce", "client-nonce", saltB64, 4096)
        assertEquals("stash-scram-sha256-v1,server-nonce,client-nonce,c3Rhc2gtdGVzdC1zYWx0IQ==,4096", msg)
        val (proof, sig) = Scram.clientProof(salted, msg)
        assertEquals("Fnb7lNFidyVkW1wbHkAEvPyKs09g/I04aBQwUNNH8Ig=", proof)
        assertEquals("KHi+RJ2dlWxNT/TY3o5jzVp9tb0pWl9XaGqB+C1pFOs=", sig)
    }

    @Test fun uppercaseSecretIsNormalised() {
        assertTrue(Scram.saltedPassword(secret.uppercase(), salt, 4096)
            .contentEquals(Scram.saltedPassword(secret, salt, 4096)))
    }

    @Test fun legacyOnlyWhenServerOffersNoScramAndNotRequired() {
        val legacy = Scram.reply(secret, "n", null, emptyList(), scramRequired = false)
        assertNotNull(legacy)
        assertEquals(secret, JSONObject(legacy!!.json).getString("hash"))
        assertNull(legacy.expectedServerSignature)
        // Downgrade after SCRAM was seen: refuse instead of leaking the reusable secret.
        assertNull(Scram.reply(secret, "n", null, emptyList(), scramRequired = true))
    }

    @Test fun refusesUnsafeIterationCounts() {
        val s = Base64.getEncoder().encodeToString(salt)
        assertNull(Scram.reply(secret, "n", Scram.Params(s, 4096), emptyList(), scramRequired = false))
        assertNull(Scram.reply(secret, "n", Scram.Params(s, 50_000_000), emptyList(), scramRequired = false))
    }

    @Test fun scramReplyUsesCacheAndSendsNoSecret() {
        val p = Scram.Params(Base64.getEncoder().encodeToString(salt), Scram.MIN_ITERATIONS)
        val fake = ByteArray(32) { 7 }
        var stored = false
        val r = Scram.reply(secret, "n", p, listOf("x"), scramRequired = true,
            cachedSalted = { fake }, storeSalted = { _, _ -> stored = true })!!
        assertFalse("cache hit must not re-derive", stored)
        val o = JSONObject(r.json)
        assertFalse(o.has("hash"))
        assertTrue(o.getString("proof").isNotEmpty())
        assertNotNull(r.expectedServerSignature)
        assertTrue(Scram.signatureMatches(r.expectedServerSignature!!, r.expectedServerSignature))
        assertFalse(Scram.signatureMatches(r.expectedServerSignature!!, "nope"))
        assertFalse(Scram.signatureMatches(r.expectedServerSignature!!, null))
    }
}
